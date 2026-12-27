//! Recovery of deleted files on XFS (V4 and V5). The images are made once by
//! the Linux kernel (`fixtures/undelete-xfs/gen.sh`) and only unpacked here.
//! `xfs_db` (the generation of every freed inode) and `xfs_logprint` (the
//! inodes the log holds) are the differential judges.

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use rawfscore::disk::FileSource;
use rawfscore::fs_engine::Engine;
use rawfscore::fs_ext4::undel::{NOTE_SIZE_ESTIMATED, NOTE_UNVERIFIED};
use rawfscore::fs_xfs::XfsFs;
use rawfscore::undel_core::{Candidate, Kind, Origin, Scan, State, Step, Undelete};
use rawfscore::undel_xf::{NOTE_OLD_COPY, NOTE_SHARED};

use crate::apfs_common::sha256;
use crate::undelete_common::*;

fn open(path: &Path) -> XfsFs {
    let src = FileSource::open(path.to_str().unwrap()).expect("open image");
    XfsFs::open(Box::new(src), 0, false).expect("open xfs")
}

fn with<T>(name: &str, f: impl FnOnce(&XfsFs, Scan, Vec<Row>) -> T) -> Option<T> {
    let img = image(&format!("undel-xfs-{name}"))?;
    let fs = open(&img);
    let scan = scan(&fs);
    Some(f(&fs, scan, manifest(&format!("undel-xfs-{name}"))))
}

/// What came out is the beginning of the original, piece by piece (a size
/// that had to be estimated rounds up to whole blocks, or stops at the last
/// block that was mapped).
fn assert_prefix(data: &[u8], r: &Row) {
    assert!(data.len() as u64 <= r.size + 4096, "{}: too long", r.path);
    for (i, want) in r.chunks.iter().enumerate() {
        let (a, b) = (i * 65536, (i + 1) * 65536);
        if b <= data.len() && b as u64 <= r.size {
            assert_eq!(&sha256(&data[a..b]), want, "{}: chunk {i}", r.path);
        }
    }
}

/// A recovered file is exact, or (size estimated) a faithful prefix.
fn assert_content(fs: &XfsFs, c: &Candidate, r: &Row) {
    let data = recover(fs, c);
    if c.has_note(NOTE_SIZE_ESTIMATED) {
        assert_prefix(&data, r);
    } else {
        assert_eq!(data.len() as u64, r.size, "{}", r.path);
        assert_eq!(sha256(&data), r.sha, "{}", r.path);
    }
}

fn gone_files(rows: &[Row]) -> impl Iterator<Item = &Row> {
    rows.iter().filter(|r| r.state == "gone" && !r.folder)
}

#[test]
fn log_holds_every_file_and_folder_with_its_exact_content() {
    let Some(()) = with("v5-log", |fs, scan, rows| {
        for r in rows.iter().filter(|r| r.state == "gone") {
            let c = get(&scan, &r.path);
            if r.folder {
                assert_eq!(c.kind, Kind::Folder, "{}", r.path);
                continue;
            }
            assert_eq!((c.state, c.origin), (State::Recoverable, Origin::Log), "{}", r.path);
            assert!(c.confidence >= 85, "{}: {}", r.path, c.confidence);
            assert_eq!(c.size, r.size);
            assert!(!c.has_note(NOTE_SIZE_ESTIMATED) && c.has_note(NOTE_OLD_COPY), "{}", r.path);
            assert_eq!(sha256(&recover(fs, c)), r.sha, "{}", r.path);
        }
        for r in rows.iter().filter(|r| r.state == "kept") {
            assert!(find(&scan, &r.path).is_none(), "{} is not deleted", r.path);
        }
        assert_tree(&scan);
        let deep = get(&scan, "/tree/a/b/deep.txt");
        assert_eq!(deep.parent, get(&scan, "/tree/a/b").ino);
        // A file of 300 extents (a block map in a btree) and holes that stay holes.
        assert_eq!(get(&scan, "/docs/frag.bin").blocks_total, 300);
        assert_eq!(get(&scan, "/docs/sparse.bin").blocks_total, 4);
        assert_eq!(scan.journal.map(|j| j.transactions > 0), Some(true));
    }) else {
        return;
    };
}

/// Without the log: freed inodes, old inode chunks and stale names.
fn bare(name: &str) {
    let Some(()) = with(name, |fs, scan, rows| {
        let mut named = 0;
        for r in gone_files(&rows) {
            let Some(c) = find(&scan, &r.path) else { continue };
            named += 1;
            if r.path.ends_with("frag.bin") {
                // The root of the block map was cleared by the kernel: only times are left.
                assert_eq!(c.state, State::MetadataOnly, "{}", r.path);
                continue;
            }
            assert_eq!(c.state, State::Recoverable, "{}", r.path);
            assert_content(fs, c, r);
        }
        assert!(named >= 4, "{named} files found by name");
        // Every freed inode is a candidate, named or not; none is invented.
        let files = scan.candidates.iter().filter(|c| c.kind == Kind::File).count();
        assert_eq!(files, gone_files(&rows).count(), "one candidate per deleted file");
        assert!(scan.candidates.iter().all(|c| c.origin != Origin::Log));
        assert_tree(&scan);
    }) else {
        return;
    };
}

#[test]
fn cleared_log_leaves_freed_inodes_and_stale_names() {
    bare("v5-bare");
}

#[test]
fn volume_without_reverse_map_is_judged_by_walking_the_live_inodes() {
    bare("v5-small");
}

#[test]
fn reused_blocks_are_never_called_good() {
    let Some(()) = with("v5-over", |fs, scan, rows| {
        for r in gone_files(&rows) {
            let Some(c) = find(&scan, &r.path) else { continue };
            if c.state == State::Recoverable {
                assert_content(fs, c, r);
            } else {
                assert_eq!(c.blocks_lost, c.blocks_total, "{}", r.path);
            }
        }
        let big = ["/docs/old0.bin", "/docs/old1.bin", "/docs/old2.bin", "/docs/old3.bin"];
        let overwritten = big.iter().filter_map(|p| find(&scan, p)).filter(|c| c.state != State::Recoverable).count();
        assert!(overwritten >= 3, "the filler took the blocks of the big files");
        assert!(scan.candidates.iter().all(|c| c.state != State::Recoverable || c.blocks_lost == 0));
    }) else {
        return;
    };
}

#[test]
fn many_files_a_short_form_folder_and_a_removed_folder() {
    let Some(()) = with("v5-many", |fs, scan, rows| {
        let mut ok = 0;
        for r in gone_files(&rows).filter(|r| r.path.starts_with("/small/") || r.path.starts_with("/gone-dir/")) {
            let c = get(&scan, &r.path);
            assert_eq!(c.state, State::Recoverable, "{}", r.path);
            assert_content(fs, c, r);
            ok += 1;
        }
        assert_eq!(ok, 50 + 20);
        let dir = get(&scan, "/gone-dir");
        assert_eq!(dir.kind, Kind::Folder);
        assert!(scan.candidates.iter().filter(|c| c.full_path().starts_with("/gone-dir/")).all(|c| c.parent == dir.ino));
        // The entry of a short-form folder is kept in the bytes the folder shrank over.
        assert!(scan.candidates.iter().any(|c| c.size >= 300 && c.size <= 303 + 4096 && c.dir.as_deref() == Some("/sf")), "the short-form entry");
        // Kept files are never listed.
        assert!(scan.candidates.iter().all(|c| !c.full_path().starts_with("/keep")));
        assert_tree(&scan);
    }) else {
        return;
    };
}

#[test]
fn data_shared_with_a_live_copy_is_intact() {
    let Some(()) = with("v5-reflink", |fs, scan, rows| {
        let copy = rows.iter().find(|r| r.path == "/r/copy.bin").unwrap();
        let c = scan.candidates.iter().find(|c| c.kind == Kind::File).expect("the deleted original");
        assert_eq!(c.state, State::Recoverable);
        assert!(c.has_note(NOTE_SHARED));
        assert_eq!(sha256(&recover(fs, c)), copy.sha);
    }) else {
        return;
    };
}

#[test]
fn a_file_deleted_while_open_is_complete() {
    let Some(()) = with("v5-open", |fs, scan, rows| {
        let r = rows.iter().find(|r| r.state == "open").unwrap();
        let c = get(&scan, &r.path);
        assert_eq!((c.origin, c.state), (Origin::InodeTable, State::Recoverable));
        assert_eq!(c.confidence, 100);
        assert_eq!(sha256(&recover(fs, c)), r.sha);
        assert!(!c.has_note(NOTE_UNVERIFIED));
    }) else {
        return;
    };
}

#[test]
fn v4_volume_log_and_freed_inodes() {
    let Some(()) = with("v4", |fs, scan, rows| {
        for r in rows.iter().filter(|r| r.state == "gone" && !r.folder) {
            let c = get(&scan, &r.path);
            assert_eq!(c.state, State::Recoverable, "{}", r.path);
            assert_content(fs, c, r);
        }
        for r in rows.iter().filter(|r| r.state == "gone" && r.folder) {
            assert_eq!(get(&scan, &r.path).kind, Kind::Folder);
        }
        // A V4 log has no checksums: its records count for less.
        assert!(scan.candidates.iter().filter(|c| c.origin == Origin::Log).all(|c| c.confidence <= 90));
    }) else {
        return;
    };
}

#[test]
fn v4_volume_with_a_cleared_log() {
    let Some(()) = with("v4-bare", |fs, scan, rows| {
        for r in gone_files(&rows) {
            if let Some(c) = find(&scan, &r.path) {
                assert_eq!(c.state, State::Recoverable, "{}", r.path);
                assert_content(fs, c, r);
            }
        }
        assert!(scan.candidates.iter().filter(|c| c.kind == Kind::File).count() >= 3);
    }) else {
        return;
    };
}

fn db(img: &Path, cmds: &[&str]) -> String {
    let mut c = Command::new("xfs_db");
    c.arg("-r");
    for x in cmds {
        c.args(["-c", x]);
    }
    let o = c.arg(img).output().expect("xfs_db");
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// First inode of every inode chunk, found through the inode B-trees of the
/// groups (single-level trees: the images are small).
fn inode_chunks(img: &Path) -> Vec<u64> {
    let sb = db(img, &["sb 0", "print agcount agblklog inopblog"]);
    let get = |k: &str| sb.lines().find(|l| l.starts_with(k)).and_then(|l| l.rsplit('=').next()).and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0);
    let shift = get("agblklog") + get("inopblog");
    let mut out = Vec::new();
    for ag in 0..get("agcount") {
        let text = db(img, &[&format!("agi {ag}"), "addr root", "print"]);
        for l in text.lines().filter(|l| l.contains(":[")) {
            if let Some(start) = l.split(":[").nth(1).and_then(|v| v.split(',').next()).and_then(|v| v.parse::<u64>().ok()) {
                out.push((ag << shift) | start);
            }
        }
    }
    out
}

#[test]
fn xfs_db_agrees_on_the_freed_inodes() {
    if !have_tool("xfs_db") {
        return;
    }
    for name in ["v5-bare", "v5-over", "v4-bare"] {
        let Some(img) = image(&format!("undel-xfs-{name}")) else { continue };
        let fs = open(&img);
        let scan = scan(&fs);
        // The generation of every freed inode (mode 0, generation set).
        let mut freed = HashSet::new();
        for ino in inode_chunks(&img).into_iter().flat_map(|c| c..c + 64) {
            let text = db(&img, &[&format!("inode {ino}"), "print core.mode core.gen"]);
            let field = |k: &str| text.lines().find(|l| l.starts_with(k)).and_then(|l| l.rsplit('=').next()).map(|v| v.trim().to_string());
            if field("core.mode").is_some_and(|m| m.trim_start_matches('0').is_empty())
                && let Some(g) = field("core.gen").and_then(|g| g.parse::<u32>().ok())
            {
                freed.insert(g);
            }
        }
        let from_inodes: Vec<&Candidate> = scan.candidates.iter().filter(|c| c.origin == Origin::InodeTable).collect();
        assert!(!from_inodes.is_empty(), "{name}");
        for c in from_inodes {
            assert!(freed.contains(&c.generation.wrapping_add(1)), "{name}: xfs_db sees no freed inode of generation {}", c.generation + 1);
        }
    }
}

#[test]
fn xfs_logprint_agrees_on_the_inodes_the_log_holds() {
    if !have_tool("xfs_logprint") {
        return;
    }
    for name in ["v5-log", "v4"] {
        let Some(img) = image(&format!("undel-xfs-{name}")) else { continue };
        let fs = open(&img);
        let scan = scan(&fs);
        let o = Command::new("xfs_logprint").args(["-t", "-s", "0"]).arg(&img).output().expect("xfs_logprint");
        let text = String::from_utf8_lossy(&o.stdout);
        let logged: HashSet<u64> = text
            .lines()
            .filter(|l| l.trim_start().starts_with("INODE:"))
            .filter_map(|l| l.split("ino:0x").nth(1))
            .filter_map(|v| u64::from_str_radix(v.split_whitespace().next()?, 16).ok())
            .collect();
        let from_log: Vec<&Candidate> = scan.candidates.iter().filter(|c| c.origin == Origin::Log && c.kind == Kind::File).collect();
        assert!(!from_log.is_empty(), "{name}");
        assert!(logged.len() >= from_log.len(), "{name}: the log has {} inodes for {} candidates", logged.len(), from_log.len());
    }
}

#[test]
fn the_search_never_writes_and_can_be_cancelled() {
    let Some(img) = image("undel-xfs-v5-many") else { return };
    let before = sha256(&std::fs::read(&img).unwrap());
    let fs = open(&img);
    let s = scan(&fs);
    for c in s.candidates.iter().take(5) {
        recover(&fs, c);
    }
    let mut first = true;
    let mut stop = |_: Step| !std::mem::replace(&mut first, false);
    let cut = fs.undelete_scan(&mut stop).expect("scan");
    assert!(cut.cancelled && cut.candidates.is_empty());
    assert_eq!(sha256(&std::fs::read(&img).unwrap()), before, "the image was written");
    assert!(Engine::undelete(&fs).is_some());
    assert!(!fs.undelete_scope().is_empty());
}

#[test]
fn damaged_metadata_gives_an_error_or_a_scan_never_a_panic() {
    let Some(img) = image("undel-xfs-v5-many") else { return };
    let len = std::fs::metadata(&img).unwrap().len();
    for seed in 1..=4u64 {
        let copy = private_copy(&img, &format!("xfs-{seed}"));
        let mut data = std::fs::read(&copy).unwrap();
        let mut rng = Lcg(seed);
        // Hits anywhere, most of them where the metadata is (the start of every group, the log).
        for _ in 0..600 {
            let at = (rng.next() % (len - 4096)) as usize;
            let at = if rng.next().is_multiple_of(2) { at & !0x3FF_FFFF | (rng.next() % 0x10_0000) as usize } else { at };
            let at = at.min(len as usize - 128);
            for b in &mut data[at..at + 1 + (rng.next() % 64) as usize] {
                *b = rng.next() as u8;
            }
        }
        crate::sparse::write(&copy, &data).unwrap();
        if let Ok(src) = FileSource::open(copy.to_str().unwrap())
            && let Ok(fs) = XfsFs::open(Box::new(src), 0, false)
            && let Ok(s) = fs.undelete_scan(&mut |_: Step| true)
        {
            for c in s.candidates.iter().take(20) {
                let path = std::env::temp_dir().join(format!("rawfs-undel-dmgx-{}-{seed}.out", std::process::id()));
                let mut f = std::fs::File::create(&path).unwrap();
                let _ = fs.undelete_write(c, &mut f, &|| false, &mut |_| {});
                let _ = std::fs::remove_file(&path);
            }
        }
        let _ = std::fs::remove_file(&copy);
    }
}

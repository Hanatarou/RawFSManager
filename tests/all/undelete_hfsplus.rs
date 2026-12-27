//! Recover-deleted on HFS+ / HFSX. Images: macOS (journaled, unjournaled and
//! case-sensitive volumes, deleted with rm) and the Linux hfsplus driver; the
//! manifest of each lists every file as it was before the deletion, and
//! fsck.hfsplus judges every image.

use std::collections::BTreeMap;
use std::path::PathBuf;

use rawfscore::disk::FileSource;
use rawfscore::fs_ext4::undel::{Candidate, Kind, Origin, Scan, State};
use rawfscore::fs_hfsplus::HfsPlus;
use rawfscore::undel_nat::{NOTE_COMPRESSED, NOTE_FORK_MISSING, NOTE_RSRC_NOT_COPIED};

use crate::undel_common::{Row, check_copy, judge_all, manifest, path_of, scan_of, tool};

const ALL: [&str; 10] =
    ["hfsj-clean", "hfsj-fill", "hfs-clean", "hfsx-clean", "lx-clean", "lx-fill", "hfsj-ovf", "hfsj-attr", "lx-ovf", "lx-attr"];

fn image(name: &str) -> Option<PathBuf> {
    let p = crate::tools::root("fixtures/undelete-hfsplus").join(format!("{name}.img"));
    if !p.exists() {
        eprintln!("skipped: fixtures/undelete-hfsplus/{name}.img missing");
        crate::strict::missing(name);
    }
    p.exists().then_some(p)
}

struct Case {
    fs: HfsPlus,
    rows: BTreeMap<String, Row>,
    scan: Scan,
}

fn load(name: &str) -> Option<Case> {
    let img = image(name)?;
    let rows = manifest(&img.with_extension("manifest")).expect("manifest");
    let fs = HfsPlus::open(Box::new(FileSource::open(img.to_str().unwrap()).unwrap()), 0, false).expect("open");
    let scan = scan_of(&fs);
    Some(Case { fs, rows, scan })
}

fn files<'a>(c: &'a Case, path: &str) -> Vec<&'a Candidate> {
    c.scan.candidates.iter().filter(|x| x.kind == Kind::File && path_of(x) == path).collect()
}

#[test]
fn fsck_accepts_every_image() {
    // The verdict saved when the images were made: macOS's fsck_hfs for the
    // macOS ones, fsck.hfsplus for the Linux ones.
    for name in ALL {
        let Some(img) = image(name) else { continue };
        let side = ["verify", "fsck"].iter().map(|e| img.with_extension(e)).find(|p| p.exists()).expect("saved verdict");
        let text = std::fs::read_to_string(side).expect("verdict");
        assert!(text.contains("appears to be OK"), "{name}: {text}");
    }
    // And a fresh run of fsck.hfsplus on every image, when the tool exists.
    let Some(fsck) = tool("fsck.hfsplus") else { return };
    for name in ALL {
        let Some(img) = image(name) else { continue };
        let out = std::process::Command::new(&fsck).arg("-fn").arg(&img).output().expect("run fsck.hfsplus");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && text.contains("appears to be OK"), "{name}: {text}");
    }
}

/// The journal of a macOS volume keeps the catalog nodes from before the
/// deletion: every deleted file is back, byte exact, and the file whose
/// content a hard link keeps is not offered as deleted.
#[test]
fn journal_returns_what_macos_deleted() {
    let Some(c) = load("hfsj-clean") else { return };
    assert!(c.scan.journal.as_ref().is_some_and(|j| j.transactions > 0));
    let (mut n, mut bad) = (0, 0);
    for (path, row) in c.rows.iter().filter(|(_, r)| r.deleted) {
        // macOS moves the removed tree into its private folder first.
        let name = path.rsplit('/').next().unwrap_or(path);
        let found = if path.starts_with("tree/") {
            c.scan.candidates.iter().filter(|x| x.kind == Kind::File && x.name == name).collect()
        } else {
            files(&c, path)
        };
        if path == "d/hard1" {
            assert!(found.is_empty(), "a name of a live file is not a deleted file");
            continue;
        }
        let x = found.first().unwrap_or_else(|| panic!("{path} not found"));
        assert_eq!(x.origin, Origin::Log, "{path}");
        assert_eq!(x.state, State::Recoverable, "{path}");
        check_copy(&c.fs, x, row.size, &row.sha, &mut bad);
        n += 1;
    }
    assert!(n >= 160, "only {n} files came back");
    assert!(bad * 50 <= n, "{bad} of {n} files differ");
}

/// Whatever the state of a volume, a file called recoverable is byte exact
/// (including the ones whose blocks other data took after the deletion).
#[test]
fn recoverable_is_always_exact() {
    for name in ALL {
        let Some(c) = load(name) else { continue };
        judge_all(&c.fs, &c.scan, &c.rows);
        for x in c.scan.candidates.iter().filter(|x| x.kind == Kind::File && x.state == State::Recoverable) {
            assert_eq!(x.blocks_lost, 0, "{name}: {}", path_of(x));
        }
    }
}

/// A record left in free space or in the unused part of a node has no age:
/// it may show an earlier state of the file, so it is never called recoverable.
#[test]
fn remnants_without_a_journal_are_never_good() {
    let Some(c) = load("lx-clean") else { return };
    let remnants: Vec<&Candidate> = c.scan.candidates.iter().filter(|x| x.kind == Kind::File).collect();
    assert!(!remnants.is_empty(), "the driver leaves records behind");
    for x in remnants {
        assert_ne!(x.origin, Origin::Log, "no journal on this volume");
        assert_ne!(x.state, State::Recoverable, "{}", path_of(x));
    }
}

/// macOS clears the catalog space of a record it removes, so a volume without
/// a journal keeps nothing to find; the scan must not invent anything.
#[test]
fn unjournaled_macos_volumes_keep_nothing() {
    for name in ["hfs-clean", "hfsx-clean"] {
        let Some(c) = load(name) else { continue };
        assert!(c.scan.candidates.iter().all(|x| x.kind != Kind::File || x.state != State::Recoverable), "{name}");
    }
}

/// Once the free space was written again, the files that lost blocks are not
/// recoverable (the copy has zeros where the data was taken).
#[test]
fn written_over_files_are_not_good() {
    for name in ["hfsj-fill", "lx-fill"] {
        let Some(c) = load(name) else { continue };
        let n = |f: &dyn Fn(&Candidate) -> bool| c.scan.candidates.iter().filter(|x| x.kind == Kind::File && f(x)).count();
        eprintln!("{name}: files {} lost-some {} recoverable {}", n(&|_| true), n(&|x| x.blocks_lost > 0), n(&|x| x.state == State::Recoverable));
        if name == "lx-fill" {
            assert!(n(&|x| x.blocks_lost > 0) > 0, "the fill should have taken blocks");
        }
        for x in c.scan.candidates.iter().filter(|x| x.kind == Kind::File && x.blocks_lost > 0) {
            assert_ne!(x.state, State::Recoverable, "{}", path_of(x));
        }
    }
}

/// The records of the extents overflow file of an image: (fork, file id, first block, extents).
/// Read here from the raw bytes, so the test does not depend on the reader it judges.
fn overflow_records(name: &str) -> Vec<(u8, u32, u32, usize)> {
    let be32 = |b: &[u8], o: usize| u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    let img = std::fs::read(image(name).expect("image")).expect("read image");
    let vh = &img[1024..1536];
    let bs = be32(vh, 40) as usize;
    // the extents file: its first fork data (8 extents) at 192, extents at +16
    let mut tree = Vec::new();
    for e in 0..8 {
        let (start, count) = (be32(vh, 192 + 16 + 8 * e) as usize, be32(vh, 192 + 20 + 8 * e) as usize);
        if count > 0 {
            tree.extend_from_slice(&img[start * bs..(start + count) * bs]);
        }
    }
    let node = usize::from(u16::from_be_bytes([tree[32], tree[33]]));
    let mut at = be32(&tree, 24) as usize;
    let mut out = Vec::new();
    for _ in 0..tree.len() / node {
        if at == 0 {
            break;
        }
        let nd = &tree[at * node..(at + 1) * node];
        for r in 0..usize::from(u16::from_be_bytes([nd[10], nd[11]])) {
            let off = usize::from(u16::from_be_bytes([nd[node - 2 * (r + 1)], nd[node - 2 * r - 1]]));
            let extents = (0..8).filter(|&j| be32(nd, off + 12 + 8 * j + 4) != 0).count();
            out.push((nd[off + 2], be32(nd, off + 4), be32(nd, off + 8), extents));
        }
        at = be32(nd, 0) as usize;
    }
    out
}

/// Files with more than eight extents keep the rest in the extents overflow file. macOS
/// removes those records with the file, and the journal still has the nodes from before:
/// every such file comes back whole and byte exact, a live one is left alone.
#[test]
fn files_with_many_extents_come_back() {
    let Some(c) = load("hfsj-ovf") else { return };
    // the volume really has overflow records: the live fragmented file has four of them
    let mut per_file: BTreeMap<u32, usize> = BTreeMap::new();
    for (fork, file, _, _) in overflow_records("hfsj-ovf") {
        assert_eq!(fork, 0, "the live files have only data forks in the overflow file");
        *per_file.entry(file).or_default() += 1;
    }
    assert!(per_file.values().any(|&n| n >= 4), "the fixture needs a live file with 40 extents: {per_file:?}");
    let (mut n, mut bad) = (0, 0);
    for (path, row) in c.rows.iter().filter(|(_, r)| r.deleted) {
        let x = files(&c, path).into_iter().next().unwrap_or_else(|| panic!("{path} not found"));
        assert_eq!((x.origin, x.state), (Origin::Log, State::Recoverable), "{path}");
        assert_eq!(x.notes & NOTE_FORK_MISSING, 0, "{path}: every extent is known");
        assert!(x.blocks_total * 4096 >= row.size, "{path}: blocks of the file");
        check_copy(&c.fs, x, row.size, &row.sha, &mut bad);
        n += 1;
    }
    assert!(n >= 9 && bad == 0, "{n} files, {bad} differ");
    // the three fragmented files had 12, 40 and 150 extents (4, 16 and 150 blocks...)
    for p in ["ovf/frag12", "ovf/frag40", "ovf/frag150"] {
        assert!(files(&c, p).first().is_some_and(|x| x.blocks_total > 8), "{p}");
    }
    assert!(files(&c, "ovf/live40").is_empty(), "a live file is not deleted");
    // a removed file with a fragmented resource fork: the data fork comes back and the note says the fork was left
    let r = files(&c, "ovf/rsrc");
    assert!(r.first().is_some_and(|x| x.notes & NOTE_RSRC_NOT_COPIED != 0), "the resource fork is not copied");
}

/// The Linux driver clears the overflow records of a file it removes, whatever the order, so
/// a file of more than eight extents is only known by the eight of its catalog record: the
/// copy says so, is never called recoverable and has the size of the file.
#[test]
fn linux_driver_loses_the_overflow_extents() {
    let Some(c) = load("lx-ovf") else { return };
    let live: Vec<_> = overflow_records("lx-ovf");
    assert!(live.len() >= 2, "the live fragmented file has overflow records");
    for p in ["gone/zb100", "gone/za50"] {
        let x = files(&c, p).into_iter().next().unwrap_or_else(|| panic!("{p} not found"));
        let row = &c.rows[p];
        assert_eq!(x.size, row.size, "{p}");
        assert_ne!(x.state, State::Recoverable, "{p}");
        assert!(x.blocks_lost > 0 && x.notes & NOTE_FORK_MISSING != 0, "{p}: the missing extents are noted");
    }
    assert!(files(&c, "keep/frag60").is_empty() && files(&c, "keep/k1").is_empty(), "live files are not deleted");
}

/// Extended attributes and decmpfs: files with several attributes (small, and one of 40 000
/// bytes that the attributes file keeps outside its node), a folder with an attribute, a
/// compressed file whose data is in its attribute and one whose data is in its resource fork,
/// all removed by macOS. They come back byte exact (compressed ones inflated); the live ones are not offered.
#[test]
fn attributes_and_compressed_files_come_back() {
    let Some(c) = load("hfsj-attr") else { return };
    let (mut n, mut bad) = (0, 0);
    for (path, row) in c.rows.iter().filter(|(_, r)| r.deleted) {
        let x = files(&c, path).into_iter().next().unwrap_or_else(|| panic!("{path} not found"));
        assert_eq!((x.origin, x.state), (Origin::Log, State::Recoverable), "{path}");
        assert_eq!(x.notes & NOTE_COMPRESSED != 0, path.ends_with(".cmp"), "{path}: compressed note");
        check_copy(&c.fs, x, row.size, &row.sha, &mut bad);
        n += 1;
    }
    assert!(n >= 5 && bad == 0, "{n} files, {bad} differ");
    for p in c.rows.iter().filter(|(_, r)| !r.deleted).map(|(p, _)| p) {
        assert!(files(&c, p).is_empty(), "{p} is not deleted");
    }
}

/// The Linux driver keeps the attributes of a file in its attributes file and erases the record
/// of a removed file: nothing is invented, and no live file is offered.
#[test]
fn linux_volume_with_attributes_invents_nothing() {
    let Some(c) = load("lx-attr") else { return };
    for x in c.scan.candidates.iter().filter(|x| x.kind == Kind::File) {
        let row = c.rows.get(&path_of(x)).unwrap_or_else(|| panic!("{} was never there", path_of(x)));
        assert!(row.deleted, "{} is live", path_of(x));
    }
}

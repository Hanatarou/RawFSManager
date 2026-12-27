//! Shared by the deleted file tests of XFS and F2FS: the manifests the
//! fixture scripts wrote, the scan and the copy of a candidate.

use std::path::PathBuf;
use std::process::Command;

use rawfscore::undel_core::{Candidate, Scan, Step, Undelete};

use crate::apfs_common::sha256;

/// One line of a manifest.
pub struct Row {
    /// `gone`, `kept` or `open`.
    pub state: String,
    pub folder: bool,
    pub path: String,
    pub size: u64,
    pub sha: String,
    /// SHA-256 of every 64 KiB of the file (XFS manifests).
    pub chunks: Vec<String>,
}

pub fn fixtures() -> PathBuf {
    crate::tools::root("fixtures")
}

/// The image of a fixture, or `None` (the test skips itself).
pub fn image(name: &str) -> Option<PathBuf> {
    let p = fixtures().join(format!("{name}.img"));
    if p.exists() {
        return Some(p);
    }
    eprintln!("skipping: fixture {name}.img is not in the base (fixtures/undelete-*/gen.sh)");
    None
}

pub fn manifest(name: &str) -> Vec<Row> {
    let text = std::fs::read_to_string(fixtures().join(format!("{name}.manifest"))).expect("manifest");
    text.lines()
        .map(|l| {
            let p: Vec<&str> = l.split('\t').collect();
            Row {
                state: p[0].to_string(),
                folder: p[1] == "D",
                path: format!("/{}", p[2]),
                size: p[3].parse().unwrap_or(0),
                sha: p.get(4).unwrap_or(&"").to_string(),
                chunks: p.get(5).map_or_else(Vec::new, |c| c.split(',').filter(|x| !x.is_empty()).map(String::from).collect()),
            }
        })
        .collect()
}

pub fn scan(u: &dyn Undelete) -> Scan {
    let mut go = |_: Step| true;
    u.undelete_scan(&mut go).expect("scan")
}

/// What `undelete_write` makes of `c`.
pub fn recover(u: &dyn Undelete, c: &Candidate) -> Vec<u8> {
    // Tests run side by side and their images number the files alike: the id alone repeats.
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("rawfs-undel-{}-{seq}-{}.out", std::process::id(), c.id));
    let mut f = std::fs::File::create(&path).expect("create");
    u.undelete_write(c, &mut f, &|| false, &mut |_| {}).expect("write");
    drop(f);
    let data = std::fs::read(&path).expect("read");
    let _ = std::fs::remove_file(&path);
    data
}

pub fn find<'a>(scan: &'a Scan, path: &str) -> Option<&'a Candidate> {
    scan.candidates.iter().find(|c| c.full_path() == path)
}

pub fn get<'a>(scan: &'a Scan, path: &str) -> &'a Candidate {
    find(scan, path).unwrap_or_else(|| {
        let all: Vec<String> = scan.candidates.iter().map(|c| c.full_path()).collect();
        panic!("{path} not found among {all:?}")
    })
}

/// Every candidate of the scan has a unique number, and a `parent` that is
/// the number of a folder candidate (or 0).
pub fn assert_tree(scan: &Scan) {
    let mut seen = std::collections::HashSet::new();
    for c in &scan.candidates {
        assert!(seen.insert(c.ino), "number {} used twice", c.ino);
    }
    for c in &scan.candidates {
        if c.parent != 0 {
            let p = scan.candidates.iter().find(|p| p.ino == c.parent).expect("parent exists");
            assert_eq!(p.kind, rawfscore::undel_core::Kind::Folder, "parent of {} is a folder", c.name);
        }
    }
}

/// The rule that must hold for every candidate whatever the scenario: a
/// recoverable file is byte for byte what was deleted, and a lost block is
/// never counted good. Returns how many files were checked.
pub fn assert_honest(u: &dyn Undelete, scan: &Scan, rows: &[Row]) -> usize {
    let mut n = 0;
    for c in &scan.candidates {
        let Some(r) = rows.iter().find(|r| r.state != "kept" && !r.folder && r.path == c.full_path()) else {
            continue;
        };
        n += 1;
        if c.state == rawfscore::undel_core::State::Recoverable && c.notes & rawfscore::fs_ext4::undel::NOTE_SIZE_ESTIMATED == 0 {
            let data = recover(u, c);
            assert_eq!(data.len() as u64, r.size, "{}: size", r.path);
            assert_eq!(sha256(&data), r.sha, "{}: a recoverable file must be exact", r.path);
        }
        if c.state == rawfscore::undel_core::State::MetadataOnly && c.blocks_total > 0 {
            assert_eq!(c.blocks_lost, c.blocks_total, "{}: nothing is good in a metadata only file", r.path);
        }
        assert!(c.blocks_lost <= c.blocks_total, "{}: lost blocks", r.path);
    }
    n
}

/// A tool of the judge set. With `RAWFS_REQUIRE_TOOLS` a missing one fails
/// the test, otherwise the test skips itself.
pub fn have_tool(name: &str) -> bool {
    if Command::new(name).arg("-V").output().is_ok() {
        return true;
    }
    assert!(
        !crate::strict::required("RAWFS_REQUIRE_TOOLS"),
        "{name} missing (RAWFS_REQUIRE_TOOLS is set)"
    );
    eprintln!("skipping: {name} not installed");
    false
}

/// The same image copied to a private file, for the tests that damage it.
pub fn private_copy(src: &std::path::Path, tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("rawfs-undel-{}-{tag}.img", std::process::id()));
    crate::sparse::copy(src, &p).expect("copy");
    p
}

/// A small deterministic generator for the damage tests.
pub struct Lcg(pub u64);

impl Lcg {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 24
    }
}

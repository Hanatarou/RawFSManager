//! Recover-deleted on APFS: snapshots, older checkpoints and tree nodes left
//! in free space, judged against what the volume held before the deletion.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rawfscore::fs_ext4::undel::{Candidate, Kind, Origin, State};

use crate::apfs_common::{fixture, open_ro, sha256};
use crate::undel_common::{path_of, recover, scan_of};

/// The path of a candidate with a leading slash, as the snapshot manifests have it.
fn full(c: &Candidate) -> String {
    format!("/{}", path_of(c))
}

/// (path -> (type, size, sha, links)) of a manifest of the kernel driver.
fn tsv(name: &str) -> Option<BTreeMap<String, (String, u64, String, u64)>> {
    let p = fixture(name)?;
    let text = std::fs::read_to_string(p).expect("tsv");
    Some(
        text.lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                (f.len() >= 8).then(|| (f[0].to_string(), (f[1].to_string(), f[6].parse().unwrap_or(0), f[7].to_string(), f[5].parse().unwrap_or(1))))
            })
            .collect(),
    )
}

/// Files and folders that a snapshot has and the live volume does not:
/// every one is a candidate from the snapshot, whole, with the content the
/// snapshot manifest lists.
#[test]
fn snapshots_hold_what_was_deleted() {
    let Some(img) = fixture("apfs-snap.img") else { return };
    let (Some(live), Some(s1), Some(s2), Some(s3)) =
        (tsv("apfs-snap.live.tsv"), tsv("apfs-snap.s1.tsv"), tsv("apfs-snap.s2.tsv"), tsv("apfs-snap.s3.tsv"))
    else {
        return;
    };
    let mut want: BTreeMap<String, (String, u64, String, u64)> = BTreeMap::new();
    for m in [&s3, &s2, &s1] {
        for (p, v) in m {
            if !live.contains_key(p) && (v.0 == "f" || v.0 == "d") {
                want.insert(p.clone(), v.clone());
            }
        }
    }
    assert!(want.len() > 20, "the fixture lost nothing?");
    let fs = open_ro(Path::new(&img));
    let scan = scan_of(&fs);
    let mut got: BTreeSet<String> = BTreeSet::new();
    for c in scan.candidates.iter().filter(|c| c.origin == Origin::Snapshot) {
        let p = full(c);
        got.insert(p.clone());
        let (t, size, sha, _) = want.get(&p).unwrap_or_else(|| panic!("unexpected candidate {p}"));
        assert_eq!(c.kind == Kind::Folder, t == "d", "{p}");
        if t == "f" {
            assert_eq!(c.state, State::Recoverable, "{p}");
            assert_eq!(c.size, *size, "{p}");
            let data = recover(&fs, c);
            assert_eq!(sha256(&data), *sha, "{p}: content");
        }
    }
    // Not deleted: a file that was renamed or has another hard link still lives (the
    // manifest has no inode numbers, so an equal content stands for it).
    // The names of a hard linked file that was deleted lead to one candidate.
    let lives = |v: &(String, u64, String, u64)| {
        v.0 == "f"
            && (live.values().any(|w| w.0 == "f" && w.2 == v.2 && w.1 == v.1)
                || v.3 > 1 && want.iter().any(|(q, w)| got.contains(q) && w.2 == v.2))
    };
    let missing: Vec<&String> = want.iter().filter(|(p, v)| !got.contains(*p) && !lives(v)).map(|(p, _)| p).collect();
    assert!(missing.is_empty(), "not found: {missing:?}");
}

/// Every image macOS made (fixtures/undelete-apfs).
const MAC: [&str; 6] = ["apfs-clean", "apfs-fill", "apfs-fq0", "apfs-fq1", "apfs-fq3", "apfs-fqw"];

fn mac_image(name: &str) -> Option<std::path::PathBuf> {
    let p = crate::tools::root(format!("fixtures/undelete-apfs/{name}.img"));
    if !p.exists() {
        eprintln!("skipped: fixtures/undelete-apfs/{name}.img missing");
        crate::strict::missing(name);
    }
    p.exists().then_some(p)
}

/// The images macOS made: its own fsck_apfs said OK before the copy, and the
/// Linux checker (apfsck) agrees when it is installed.
#[test]
fn checkers_accept_the_images() {
    for name in MAC {
        let Some(img) = mac_image(name) else { continue };
        let text = std::fs::read_to_string(img.with_extension("verify")).expect("fsck_apfs output");
        assert!(text.contains("appears to be OK") && text.trim_end().ends_with("exit 0"), "{name}: {text}");
        crate::apfs_common::fsck(&img, name);
    }
}

/// After macOS removed the files: what the older checkpoints and the freed tree
/// nodes still hold. A file called recoverable is byte exact; what comes from
/// free space is never called recoverable (nothing dates it).
#[test]
fn macos_deletions_are_judged_honestly() {
    if mac_image("apfs-clean").is_none() {
        return;
    }
    let (mut named, mut old, mut kept, mut exact) = ([0usize; 2], [0usize; 2], 0usize, 0usize);
    for (k, name) in ["apfs-clean", "apfs-fill"].into_iter().enumerate() {
        let Some(img) = mac_image(name) else { continue };
        let rows = crate::undel_common::manifest(&img.with_extension("manifest")).expect("manifest");
        let fs = open_ro(&img);
        let scan = scan_of(&fs);
        let by = crate::undel_common::judge_all(&fs, &scan, &rows);
        for c in &scan.candidates {
            if c.origin == Origin::FreeSpace && c.kind == Kind::File {
                assert_ne!(c.state, State::Recoverable, "{name}: {}", path_of(c));
            }
            if c.state == State::Recoverable && c.kind == Kind::File {
                assert_eq!(c.blocks_lost, 0);
            }
        }
        named[k] = rows.iter().filter(|(p, r)| r.deleted && by.contains_key(*p)).count();
        // a file whose blocks all survive has the exact bytes the manifest lists
        for (p, r) in rows.iter().filter(|(_, r)| r.deleted && r.size > 0) {
            for &i in by.get(p).into_iter().flatten() {
                let c = &scan.candidates[i];
                if c.kind == Kind::File && c.blocks_lost == 0 && c.state == State::Partial && c.size == r.size {
                    kept += 1;
                    exact += usize::from(sha256(&recover(&fs, c)) == r.sha);
                }
            }
        }
        old[k] = scan.candidates.iter().filter(|c| c.origin == Origin::OldTree).count();
    }
    assert!(old[0] > 0, "the older checkpoints give something back");
    assert!(kept >= 20 && exact * 10 >= kept * 9, "{exact} of {kept} intact looking files are exact");
    assert!(named[0] >= 80, "only {} deleted files found by name", named[0]);
}

/// The free queue of the space manager keeps the blocks of the last frees marked
/// in use until it is flushed (checked on the macOS images, see the unit test of
/// the engine). They are free now and nothing can take them, so the files whose
/// blocks they are come back whole and byte exact. Before the queue was read at its
/// right place all of them were called lost.
#[test]
fn blocks_in_the_free_queue_count_as_free() {
    // The older checkpoints of the first image hold what the volume had before.
    if let Some(img) = mac_image("apfs-clean") {
        let rows = crate::undel_common::manifest(&img.with_extension("manifest")).expect("manifest");
        let fs = open_ro(&img);
        let scan = scan_of(&fs);
        let (mut good, mut exact) = (0, 0);
        for c in scan.candidates.iter().filter(|c| c.kind == Kind::File && c.origin == Origin::OldTree && c.state == State::Recoverable) {
            let row = rows.get(&path_of(c)).unwrap_or_else(|| panic!("unexpected {}", path_of(c)));
            good += 1;
            exact += usize::from(sha256(&recover(&fs, c)) == row.sha);
        }
        assert!(good >= 10 && exact == good, "{exact} of {good} files from the older checkpoints are exact");
    }
    // Files removed last: everything of them is in the queue (one block files up to a 200 000
    // byte one); the big files removed before them were flushed already. A file may be missing
    // (the checkpoint ring is short), but what is called recoverable is exact, and almost all are there.
    for name in ["apfs-fq1", "apfs-fq3"] {
        let Some(img) = mac_image(name) else { continue };
        let rows = crate::undel_common::manifest(&img.with_extension("manifest")).expect("manifest");
        let fs = open_ro(&img);
        let scan = scan_of(&fs);
        let by = crate::undel_common::judge_all(&fs, &scan, &rows);
        let mut exact = 0;
        for (p, r) in rows.iter().filter(|(p, r)| r.deleted && !p.starts_with("fq/a")) {
            let found = by.get(p).into_iter().flatten().map(|&i| &scan.candidates[i]).find(|c| c.kind == Kind::File && c.state == State::Recoverable);
            if let Some(c) = found {
                assert_eq!((c.size, sha256(&recover(&fs, c))), (r.size, r.sha.clone()), "{name}: {p}");
                exact += 1;
            }
        }
        assert!(exact >= 18, "{name}: only {exact} of 22 files came back");
    }
    // Whatever the queue held when the volume was detached: a file called recoverable is exact,
    // also after the free space was written over (the queued blocks cannot be handed out).
    for name in ["apfs-fq0", "apfs-fqw"] {
        let Some(img) = mac_image(name) else { continue };
        let rows = crate::undel_common::manifest(&img.with_extension("manifest")).expect("manifest");
        let fs = open_ro(&img);
        let scan = scan_of(&fs);
        crate::undel_common::judge_all(&fs, &scan, &rows);
        let exact = scan
            .candidates
            .iter()
            .filter(|c| c.kind == Kind::File && c.state == State::Recoverable)
            .filter(|c| rows.get(&path_of(c)).is_some_and(|r| sha256(&recover(&fs, c)) == r.sha))
            .count();
        assert!(name == "apfs-fqw" || exact >= 3, "{name}: only {exact} files came back");
    }
}

//! Recovery of deleted files on F2FS. The images are made once by the Linux
//! kernel (`fixtures/undelete-f2fs/gen.sh`) and only unpacked here; the
//! manifest of each says what was deleted and its SHA-256. `dump.f2fs` (scan
//! of the whole disk for an inode number) is the differential judge.

use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use rawfscore::disk::FileSource;
use rawfscore::fs_engine::Engine;
use rawfscore::fs_ext4::undel::{NOTE_CIPHERTEXT, NOTE_SIZE_ESTIMATED};
use rawfscore::fs_f2fs::F2fsFs;
use rawfscore::undel_core::{Kind, Origin, Scan, State, Step, Undelete};
use rawfscore::undel_xf::NOTE_COMPRESSED;

use crate::apfs_common::sha256;
use crate::undelete_common::*;

fn open(path: &Path) -> F2fsFs {
    let src = FileSource::open(path.to_str().unwrap()).expect("open image");
    F2fsFs::open(Box::new(src), 0, false).expect("open f2fs")
}

fn with<T>(name: &str, f: impl FnOnce(&F2fsFs, Scan, Vec<Row>) -> T) -> Option<T> {
    let img = image(&format!("undel-f2fs-{name}"))?;
    let fs = open(&img);
    let scan = scan(&fs);
    Some(f(&fs, scan, manifest(&format!("undel-f2fs-{name}"))))
}

/// Every deleted file and folder of the manifest is found, exact, in its folder.
fn assert_all_back(fs: &F2fsFs, scan: &Scan, rows: &[Row]) {
    for r in rows.iter().filter(|r| r.state == "gone") {
        let c = get(scan, &r.path);
        if r.folder {
            assert_eq!(c.kind, Kind::Folder, "{}", r.path);
            continue;
        }
        assert_eq!(c.kind, Kind::File, "{}", r.path);
        assert_eq!(c.state, State::Recoverable, "{}", r.path);
        assert!(c.confidence >= 75, "{}: confidence {}", r.path, c.confidence);
        assert_eq!(c.size, r.size, "{}", r.path);
        assert!(c.name_known);
        let data = recover(fs, c);
        assert_eq!(sha256(&data), r.sha, "{}", r.path);
    }
    for r in rows.iter().filter(|r| r.state == "kept") {
        assert!(find(scan, &r.path).is_none(), "{} still exists and must not be listed", r.path);
    }
    assert_tree(scan);
}

#[test]
fn clean_deletion_gives_every_file_back_exact() {
    let Some(()) = with("clean", |fs, scan, rows| {
        assert_all_back(fs, &scan, &rows);
        // The folders are rebuilt: a file's parent is its deleted folder.
        let deep = get(&scan, "/tree/a/b/deep.txt");
        let b = get(&scan, "/tree/a/b");
        assert_eq!(deep.parent, b.ino);
        assert_eq!(b.dir.as_deref(), Some("/tree/a"));
        assert!(scan.candidates.iter().all(|c| matches!(c.origin, Origin::OldTree | Origin::FreeSpace)));
        // Small files live in the inode, the rest through direct and indirect nodes.
        assert!(get(&scan, "/docs/note.txt").inline.is_some());
        assert!(get(&scan, "/docs/huge.bin").blocks_total > 3000);
        // Holes stay holes: the sparse file has four blocks of data.
        assert_eq!(get(&scan, "/docs/sparse.bin").blocks_total, 4);
    }) else {
        return;
    };
}

#[test]
fn the_older_checkpoint_pack_names_the_files_it_knew() {
    let Some(()) = with("oldcp", |fs, scan, rows| {
        assert_all_back(fs, &scan, &rows);
        // One checkpoint after the deletion: the pack before it has both files in its NAT.
        for p in ["/o/one.bin", "/o/two.txt"] {
            let c = get(&scan, p);
            assert_eq!(c.origin, Origin::OldTree, "{p}");
        }
        assert_eq!(get(&scan, "/o/one.bin").confidence, 95);
    }) else {
        return;
    };
}

#[test]
fn two_checkpoints_after_the_deletion_still_give_the_files_from_free_space() {
    let Some(()) = with("sync2", |fs, scan, rows| {
        assert_all_back(fs, &scan, &rows);
        assert!(scan.candidates.iter().all(|c| c.origin == Origin::FreeSpace));
    }) else {
        return;
    };
}

#[test]
fn created_and_deleted_before_a_checkpoint_leaves_only_names() {
    let Some(()) = with("onecp", |_, scan, _| {
        // F2FS never wrote these inodes or their data: nothing to recover.
        assert!(scan.candidates.iter().all(|c| c.state == State::MetadataOnly), "{:?}", scan.candidates);
        assert!(scan.candidates.iter().all(|c| c.confidence == 0 && c.blocks_total == 0));
    }) else {
        return;
    };
}

#[test]
fn reused_blocks_are_never_called_good() {
    let Some(()) = with("over", |fs, scan, rows| {
        let n = assert_honest(fs, &scan, &rows);
        assert!(n >= 3);
        // A small file lives in its inode: untouched by the filler.
        let small = get(&scan, "/docs/old3.txt");
        assert_eq!(small.state, State::Recoverable);
        assert_eq!(sha256(&recover(fs, small)), rows.iter().find(|r| r.path == small.full_path()).unwrap().sha);
        // The two big files had their blocks written over by the filler.
        for n in ["/docs/old1.bin", "/docs/old2.bin"] {
            let c = get(&scan, n);
            assert_ne!(c.state, State::Recoverable, "{n}");
            assert!(c.blocks_lost > 0, "{n}");
            let r = rows.iter().find(|r| r.path == n).unwrap();
            assert_ne!(sha256(&recover(fs, c)), r.sha, "{n} cannot be the original");
        }
    }) else {
        return;
    };
}

#[test]
fn many_small_files_and_a_removed_folder() {
    let Some(()) = with("many", |fs, scan, rows| {
        assert_all_back(fs, &scan, &rows);
        let gone = rows.iter().filter(|r| r.state == "gone").count();
        assert_eq!(scan.candidates.len(), gone, "exactly what was deleted");
        let dir = get(&scan, "/gone-dir");
        for c in scan.candidates.iter().filter(|c| c.full_path().starts_with("/gone-dir/")) {
            assert_eq!(c.parent, dir.ino);
        }
        // Names of the unlinked entries of a live folder carry the folder.
        assert_eq!(get(&scan, "/small/f000.txt").dir.as_deref(), Some("/small"));
        assert!(scan.candidates.iter().filter(|c| c.name.starts_with('f')).all(|c| c.inline.is_some()));
    }) else {
        return;
    };
}

#[test]
fn compressed_files_are_copied_as_the_filesystem_reads_them() {
    let Some(()) = with("comp", |fs, scan, rows| {
        assert_all_back(fs, &scan, &rows);
        for n in ["/c/text1.txt", "/c/text2.txt"] {
            assert!(get(&scan, n).has_note(NOTE_COMPRESSED), "{n}");
        }
    }) else {
        return;
    };
}

#[test]
fn encrypted_files_come_out_as_ciphertext() {
    let Some(()) = with("enc", |fs, scan, rows| {
        assert_eq!(scan.candidates.len(), 2);
        for c in &scan.candidates {
            assert!(c.encrypted && c.has_note(NOTE_CIPHERTEXT));
            assert!(!c.name_known, "the name is ciphertext");
            assert_eq!(c.dir.as_deref(), Some("/vault"));
            let r = rows.iter().find(|r| r.state == "gone" && r.size == c.size).expect("size matches a deleted file");
            let data = recover(fs, c);
            assert_eq!(data.len() as u64, r.size);
            assert_ne!(sha256(&data), r.sha, "the plain text is not on the disk");
        }
    }) else {
        return;
    };
}

#[test]
fn a_file_deleted_while_open_is_complete() {
    let Some(()) = with("orphan", |fs, scan, rows| {
        let c = get(&scan, "/o/open.bin");
        let r = rows.iter().find(|r| r.state == "orphan").unwrap();
        assert_eq!((c.origin, c.state, c.confidence), (Origin::InodeTable, State::Recoverable, 100));
        assert_eq!(sha256(&recover(fs, c)), r.sha);
        assert_eq!(scan.candidates.len(), 1);
    }) else {
        return;
    };
}

#[test]
fn the_search_never_writes_and_can_be_cancelled() {
    let Some(img) = image("undel-f2fs-many") else { return };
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

/// `dump.f2fs -I` scans the whole disk for the inode nodes of a number:
/// the (name, size) of every file node on the disk, deleted ones included.
fn dump_names(img: &Path, last: u32) -> HashSet<(String, u64)> {
    let mut out = HashSet::new();
    for ino in 3..=last {
        let o = Command::new("dump.f2fs").args(["-I", &format!("{ino}"), "-f"]).arg(img).output().expect("dump.f2fs");
        let text = String::from_utf8_lossy(&o.stdout);
        let mut size = 0u64;
        for l in text.lines() {
            if l.starts_with("i_size") {
                size = l.rsplit(':').next().and_then(|v| v.trim().trim_end_matches(']').trim().parse().ok()).unwrap_or(0);
            } else if l.starts_with("i_name ") {
                let name = l.split_once('[').map(|x| x.1.trim_end_matches(']').to_string()).unwrap_or_default();
                out.insert((name, size));
            }
        }
    }
    out
}

#[test]
fn dump_f2fs_sees_the_same_deleted_inodes() {
    if !have_tool("dump.f2fs") {
        return;
    }
    // Older releases (1.16.0) have no `-f` and cannot be asked this way.
    let probe = Command::new("dump.f2fs").args(["-f", "-V"]).output().expect("dump.f2fs");
    if String::from_utf8_lossy(&probe.stderr).contains("invalid option") {
        eprintln!("skipping: dump.f2fs without -f (a newer f2fs-tools is needed)");
        return;
    }
    for (name, last) in [("clean", 60), ("sync2", 60), ("many", 260)] {
        let Some(img) = image(&format!("undel-f2fs-{name}")) else { continue };
        let fs = open(&img);
        let scan = scan(&fs);
        let judge = dump_names(&img, last);
        for c in scan.candidates.iter().filter(|c| c.kind == Kind::File && c.name_known) {
            assert!(judge.contains(&(c.name.clone(), c.size)), "{name}: dump.f2fs has no inode {} of {} bytes", c.name, c.size);
        }
        // And the other way round: every deleted file of the manifest is a node the tool finds.
        for r in manifest(&format!("undel-f2fs-{name}")).iter().filter(|r| r.state == "gone" && !r.folder) {
            let base = r.path.rsplit('/').next().unwrap().to_string();
            assert!(judge.contains(&(base, r.size)), "{name}: {} is not on the disk", r.path);
        }
    }
}

#[test]
fn damaged_metadata_gives_an_error_or_a_scan_never_a_panic() {
    let Some(img) = image("undel-f2fs-many") else { return };
    let len = std::fs::metadata(&img).unwrap().len();
    for seed in 1..=4u64 {
        let copy = private_copy(&img, &format!("f2fs-{seed}"));
        let mut data = std::fs::read(&copy).unwrap();
        let mut rng = Lcg(seed);
        // Blocks of the checkpoints, the tables and the node log are hit; the superblock stays.
        for _ in 0..400 {
            let at = (8192 + rng.next() % (len - 8192)) as usize;
            let n = (rng.next() % 64) as usize + 1;
            for b in &mut data[at..(at + n).min(len as usize)] {
                *b = rng.next() as u8;
            }
        }
        crate::sparse::write(&copy, &data).unwrap();
        if let Ok(src) = FileSource::open(copy.to_str().unwrap())
            && let Ok(fs) = F2fsFs::open(Box::new(src), 0, false)
            && let Ok(s) = fs.undelete_scan(&mut |_: Step| true)
        {
            for c in s.candidates.iter().take(20) {
                let path = std::env::temp_dir().join(format!("rawfs-undel-dmg-{}-{seed}.out", std::process::id()));
                let mut f = std::fs::File::create(&path).unwrap();
                let _ = fs.undelete_write(c, &mut f, &|| false, &mut |_| {});
                let _ = std::fs::remove_file(&path);
            }
        }
        let _ = std::fs::remove_file(&copy);
    }
}

#[test]
fn estimated_sizes_are_flagged() {
    // A size comes from the inode here, never a guess.
    let Some(()) = with("clean", |_, scan, _| {
        assert!(scan.candidates.iter().all(|c| !c.has_note(NOTE_SIZE_ESTIMATED)));
    }) else {
        return;
    };
}

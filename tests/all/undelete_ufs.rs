//! Recover-deleted on UFS1/UFS2 images that FreeBSD and NetBSD made and
//! emptied themselves (plain, soft updates, soft updates with journal,
//! gjournal, WAPBL; UFS1 and UFS2), judged by the manifest taken before the
//! deletion and by fsck_ffs of the same system.

use std::path::{Path, PathBuf};

use rawfscore::disk::FileSource;
use rawfscore::fs_ext4::undel::{Candidate, Kind, Origin, Scan, State};
use rawfscore::fs_ufs::UfsFs;
use rawfscore::undel_nat::NOTE_NAME_SLACK;

use crate::undel_common::{recover, scan_of, sha256, tool_if_present};
use rawfscore::undel_nat::{NOTE_AS_OF_COPY, NOTE_FROM_JOURNAL};

const VARIANTS: [&str; 8] = ["u2", "u2su", "u2j", "u1su", "u1", "u1j", "u2gj", "u1gj"];
const SCENES: [&str; 3] = ["clean", "part", "fill"];

fn image(name: &str) -> Option<PathBuf> {
    let p = crate::tools::root("fixtures/undelete-ufs").join(format!("{name}.img"));
    if !p.exists() {
        eprintln!("skipped: fixtures/undelete-ufs/{name}.img missing");
        crate::strict::missing(name);
    }
    p.exists().then_some(p)
}

/// A deleted file as the manifest lists it.
struct Row {
    path: String,
    size: u64,
    sha: String,
    ino: u32,
}

fn rows(img: &Path) -> Vec<Row> {
    let text = std::fs::read_to_string(img.with_extension("manifest")).expect("manifest");
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('|').collect();
            (f.len() == 5 && f[0] == "D").then(|| Row {
                path: f[1].into(),
                size: f[2].parse().unwrap_or(0),
                sha: f[3].into(),
                ino: f[4].parse().unwrap_or(0),
            })
        })
        .collect()
}

fn open(p: &Path) -> UfsFs {
    UfsFs::open(Box::new(FileSource::open(p.to_str().unwrap()).unwrap()), 0, false).expect("open")
}

/// The candidate of an inode (the name is only known from a directory remnant).
fn by_ino(scan: &Scan, ino: u32) -> Option<&Candidate> {
    scan.candidates.iter().find(|c| c.name == format!("#{ino}"))
}

#[test]
fn fsck_of_freebsd_accepts_every_image() {
    for v in VARIANTS {
        for s in SCENES {
            let Some(img) = image(&format!("{v}-{s}")) else { continue };
            let text = std::fs::read_to_string(img.with_extension("fsck")).expect("fsck output");
            assert!(text.contains("fsck exit 0"), "{v}-{s}: {text}");
            // UFS1 has no journal recovery in fsck_ffs: it says so and checks the whole volume (exit 0 above).
            let ufs1_journal = v == "u1j" && text.contains("Skipping journal, falling through to full fsck");
            assert!(!text.contains("WARNING") && (ufs1_journal || !text.contains("UNEXPECTED")), "{v}-{s}: {text}");
        }
    }
    // The same images through a local fsck_ffs, when there is one (the
    // checks above are the ones that count; this is extra).
    if let Some(fsck) = tool_if_present("fsck_ffs") {
        for v in VARIANTS.iter().filter(|v| **v != "u1j") {
            let Some(img) = image(&format!("{v}-clean")) else { continue };
            let out = std::process::Command::new(&fsck).arg("-n").arg(&img).output().expect("run fsck_ffs");
            assert!(out.status.success(), "{v}: {}", String::from_utf8_lossy(&out.stdout));
        }
    }
}

/// Without a journal nothing says where the data was: the kernel clears the
/// block list of a removed file, so every deleted inode is known (times,
/// owner) but none is recoverable, and the scan does not pretend otherwise.
#[test]
fn without_a_journal_only_metadata_is_left() {
    for v in ["u2", "u2su", "u1su"] {
        for s in SCENES {
            let Some(img) = image(&format!("{v}-{s}")) else { continue };
            let fs = open(&img);
            let scan = scan_of(&fs);
            for r in rows(&img) {
                let c = by_ino(&scan, r.ino).unwrap_or_else(|| panic!("{v}-{s}: {} (inode {}) not found", r.path, r.ino));
                assert_eq!(c.state, State::MetadataOnly, "{v}-{s}: {}", r.path);
                assert_eq!(c.origin, Origin::Catalog);
                assert!(c.dtime > 0 && c.mtime > 0, "{v}-{s}: {}: times", r.path);
            }
        }
    }
}

/// The soft updates journal keeps the blocks of every file removed. The size
/// is not in it, so the copy is a "partial" one with the size estimated; the
/// bytes that are there are exact.
#[test]
fn journal_gives_the_blocks_back() {
    let Some(img) = image("u2j-clean") else { return };
    let fs = open(&img);
    let scan = scan_of(&fs);
    assert!(scan.journal.as_ref().is_some_and(|j| j.transactions > 0));
    for r in rows(&img) {
        let c = by_ino(&scan, r.ino).unwrap_or_else(|| panic!("{} not found", r.path));
        if r.size == 0 {
            continue;
        }
        assert_eq!(c.origin, Origin::Log, "{}", r.path);
        assert_eq!(c.state, State::Partial, "{}: the size is not known", r.path);
        assert_eq!(c.blocks_lost, 0, "{}", r.path);
        assert!(c.size >= r.size, "{}: estimate {} below {}", r.path, c.size, r.size);
        // FreeBSD discards the data blocks of the folder tree it removes (zeros).
        if r.path.starts_with("tree/") {
            continue;
        }
        let data = recover(&fs, c);
        // The last file written had not reached the disk when the kernel
        // removed it: its blocks are zeros in the image itself.
        if data[..r.size as usize].iter().any(|&b| b != 0) {
            assert_eq!(sha256(&data[..r.size as usize]), r.sha, "{}", r.path);
        } else {
            assert_eq!(r.path, "many/e039", "only the last file never reached the disk");
        }
        // the folder is the live one the journal names
        let top = r.path.split('/').next().unwrap_or("");
        if top != "tree" {
            assert_eq!(c.dir.as_deref(), Some(format!("/{top}").as_str()), "{}", r.path);
        }
    }
}

/// After other files took the space, a file that lost a block is never
/// recoverable and the bytes of a block that is still there are exact.
#[test]
fn written_over_blocks_are_zeros() {
    for s in ["part", "fill"] {
        let Some(img) = image(&format!("u2j-{s}")) else { continue };
        let fs = open(&img);
        let scan = scan_of(&fs);
        let mut lost = 0;
        for r in rows(&img).iter().filter(|r| r.size > 0) {
            let Some(c) = by_ino(&scan, r.ino) else { continue };
            if c.blocks_lost > 0 {
                lost += 1;
                assert_ne!(c.state, State::Recoverable, "{}", r.path);
            } else if c.state != State::MetadataOnly && !r.path.starts_with("tree/") {
                assert_eq!(sha256(&recover(&fs, c)[..r.size as usize]), r.sha, "{}", r.path);
            }
        }
        if s == "fill" {
            assert!(lost > 0, "the fill should have taken blocks");
        }
    }
}

/// A directory entry that was unlinked keeps its name in the slack of the
/// entry before it on the systems that do not clear it (NetBSD, OpenBSD,
/// older FreeBSD). FreeBSD 15 clears it, so the entry is put back by hand in
/// the root folder of a real image, the way the older kernels leave it.
#[test]
fn name_in_directory_slack_is_found() {
    let Some(img) = image("u2-clean") else { return };
    let want = rows(&img).into_iter().find(|r| r.path == "gone/small").expect("row");
    let mut bytes = std::fs::read(&img).expect("read image");
    // the last entry of the root folder ("many") owns the rest of its block
    let at = bytes.windows(5).position(|w| w == b"many\0").expect("root folder entry") - 8;
    let reclen = usize::from(u16::from_le_bytes([bytes[at + 4], bytes[at + 5]]));
    let used = 16; // 8 header bytes, the name and its end byte, rounded up to 4
    let slack = at + used;
    let name = b"removed.txt";
    let mut e = Vec::new();
    e.extend_from_slice(&want.ino.to_le_bytes());
    e.extend_from_slice(&((reclen - used) as u16).to_le_bytes());
    e.extend_from_slice(&[8, name.len() as u8]);
    e.extend_from_slice(name);
    e.push(0);
    bytes[slack..slack + e.len()].copy_from_slice(&e);
    let tmp = std::env::temp_dir().join(format!("rawfs-undel-ufs-slack-{}.img", std::process::id()));
    crate::sparse::write(&tmp, &bytes).expect("write image");
    let fs = open(&tmp);
    let scan = scan_of(&fs);
    let _ = std::fs::remove_file(&tmp);
    let c = scan.candidates.iter().find(|c| c.name == "removed.txt").unwrap_or_else(|| {
        panic!("candidate {} among {:?}", want.ino, scan.candidates.iter().take(8).map(|c| (c.name.clone(), c.name_known)).collect::<Vec<_>>())
    });
    assert_eq!(c.dir.as_deref(), Some(""));
    assert!(c.name_known);
    assert_ne!(c.notes & NOTE_NAME_SLACK, 0);
    assert_eq!(c.kind, Kind::File);
}


// ---- NetBSD (WAPBL, plain), FreeBSD gjournal and UFS1 ----------------------

/// The candidate of a manifest row: named like the file, or `#inode`, with the size of the row
/// (the engine may show the same inode number twice when it was used again).
fn of_row<'a>(scan: &'a Scan, r: &Row) -> Option<&'a Candidate> {
    let base = r.path.rsplit('/').next().unwrap_or("");
    let hits = scan.candidates.iter().filter(|c| c.kind == Kind::File && (c.name == base || c.name == format!("#{}", r.ino)));
    let mut best: Option<&Candidate> = None;
    for c in hits {
        let rank = |c: &Candidate| (c.name.starts_with('#') || c.dir.as_deref() == Some(dir_of(&r.path).as_str()), c.size == r.size, c.state != State::MetadataOnly);
        let better = best.is_none_or(|b| rank(c) > rank(b));
        if better {
            best = Some(c);
        }
    }
    best
}

fn dir_of(path: &str) -> String {
    format!("/{}", path.rsplit_once('/').map_or("", |x| x.0))
}

type Tally = (usize, usize, usize, usize, usize);

/// What the scan of an image made of its deleted files: (recoverable, partial, metadata only, named, without a candidate).
fn tally(name: &str) -> Option<Tally> {
    let img = image(name)?;
    let fs = open(&img);
    let scan = scan_of(&fs);
    let mut t = (0, 0, 0, 0, 0);
    for r in rows(&img) {
        let Some(c) = of_row(&scan, &r) else {
            t.4 += 1;
            continue;
        };
        match c.state {
            State::Recoverable => t.0 += 1,
            State::Partial => t.1 += 1,
            State::MetadataOnly => t.2 += 1,
        }
        if c.name_known {
            assert_eq!(c.name, r.path.rsplit('/').next().unwrap_or(""), "{name}: a wrong name for {}", r.path);
            t.3 += 1;
        }
        if c.state != State::MetadataOnly && c.blocks_lost == 0 && c.size == r.size {
            assert_eq!(sha256(&recover(&fs, c)[..r.size as usize]), r.sha, "{name}: {}", r.path);
        }
        if c.state == State::Recoverable && r.size > 0 {
            assert_eq!(c.blocks_lost, 0, "{name}: {}", r.path);
            assert_eq!(c.size, r.size, "{name}: {}", r.path);
        }
    }
    Some(t)
}

/// NetBSD's own `fsck_ffs` (the Linux build of tools/judge_ufs42.sh) on the clean images.
fn nbsd_fsck() -> Option<PathBuf> {
    std::env::var_os("RAWFS_NBSD_FSCK")
        .map(PathBuf::from)
        .into_iter()
        .chain(["/tmp/ufs42-judge2/fsck_ffs", "/tmp/ufs42-judge/fsck_ffs"].map(PathBuf::from))
        .find(|p| p.exists())
}

#[test]
fn fsck_of_netbsd_accepts_the_netbsd_images() {
    for n in NETBSD {
        let Some(img) = image(n) else { continue };
        let text = std::fs::read_to_string(img.with_extension("fsck")).expect("fsck output");
        assert!(text.contains("fsck exit 0") && text.contains("Phase 5"), "{n}: {text}");
        assert!(!text.contains("UNEXPECTED") && !text.contains("WARNING"), "{n}: {text}");
    }
    let Some(fsck) = nbsd_fsck() else {
        crate::strict::missing_tool("NetBSD fsck_ffs");
        return;
    };
    for n in NETBSD {
        let Some(img) = image(n) else { continue };
        let out = std::process::Command::new(&fsck).arg("-n").arg("-f").arg(&img).output().expect("run fsck_ffs");
        assert!(out.status.success(), "{n}: {}", String::from_utf8_lossy(&out.stdout));
    }
}

const NETBSD: [&str; 10] = [
    "nbw2-clean", "nbw2-part", "nbw2-fill", "nb2-clean", "nbw2-clean2", "nbw2-clean3", "nbw1-clean", "nbw1-part", "nbw1-fill", "nb1-clean",
];

/// What the scan makes of every image's deleted files, as the stored images are:
/// (image, recoverable, partial, metadata only, named, without a candidate).
/// The WAPBL numbers are what each log still held when the image was made: a log restarts at its
/// beginning whenever it has drained, so how much of the old transactions survives differs from
/// image to image (`nbw1-clean`, `nbw2-clean` and `nbw2-clean3` kept every old record, `nbw2-part` none).
const TALLIES: [(&str, Tally); 22] = [
    ("u1-clean", (0, 0, 49, 0, 0)),
    ("u1-part", (0, 0, 49, 0, 0)),
    ("u1-fill", (0, 0, 46, 0, 3)),
    ("u1j-clean", (0, 47, 2, 0, 0)),
    ("u1j-part", (0, 46, 3, 0, 0)),
    ("u1j-fill", (0, 12, 37, 0, 0)),
    ("u2gj-clean", (47, 0, 2, 49, 0)),
    ("u2gj-part", (47, 0, 2, 49, 0)),
    ("u2gj-fill", (47, 0, 2, 49, 0)),
    ("u1gj-clean", (47, 0, 2, 49, 0)),
    ("u1gj-part", (47, 0, 2, 49, 0)),
    ("u1gj-fill", (47, 0, 2, 49, 0)),
    ("nb2-clean", (0, 0, 49, 45, 0)),
    ("nb1-clean", (0, 0, 49, 45, 0)),
    ("nbw2-clean", (47, 0, 2, 49, 0)),
    ("nbw2-part", (0, 0, 49, 45, 0)),
    ("nbw2-fill", (0, 0, 46, 45, 3)),
    ("nbw2-clean2", (3, 0, 46, 45, 0)),
    ("nbw2-clean3", (47, 0, 2, 49, 0)),
    ("nbw1-clean", (47, 0, 2, 45, 0)),
    ("nbw1-part", (0, 0, 49, 45, 0)),
    ("nbw1-fill", (0, 0, 42, 41, 7)),
];

#[test]
fn every_image_gives_its_exact_tally() {
    for (n, want) in TALLIES {
        let Some(got) = tally(n) else { continue };
        assert_eq!(got, want, "{n}");
    }
}


/// The old log gives names, folders, sizes, block lists and (gjournal) the data of every
/// removed file, whatever happened to the volume afterwards: the journal holds the
/// content as it was, so even blocks that other files took since are read from it.
#[test]
fn gjournal_gives_every_file_back_with_its_name() {
    for n in ["u2gj-clean", "u2gj-part", "u2gj-fill", "u1gj-clean", "u1gj-part", "u1gj-fill"] {
        let Some(img) = image(n) else { continue };
        let fs = open(&img);
        let scan = scan_of(&fs);
        assert!(scan.journal.as_ref().is_some_and(|j| j.transactions > 0), "{n}");
        for r in rows(&img) {
            let c = of_row(&scan, &r).unwrap_or_else(|| panic!("{n}: {}", r.path));
            assert_eq!(c.dir.as_deref(), Some(dir_of(&r.path).as_str()), "{n}: {}", r.path);
            assert!(c.name_known, "{n}: {}", r.path);
            assert!(c.ctime > 0 && c.mtime > 0, "{n}: {}: times", r.path);
            if r.size == 0 {
                assert_eq!(c.state, State::MetadataOnly, "{n}: {}", r.path);
                continue;
            }
            assert_eq!((c.state, c.origin, c.size, c.blocks_lost), (State::Recoverable, Origin::Log, r.size, 0), "{n}: {}", r.path);
            assert_ne!(c.notes & (NOTE_FROM_JOURNAL | NOTE_AS_OF_COPY), 0, "{n}: {}", r.path);
            assert_eq!(sha256(&recover(&fs, c)[..r.size as usize]), r.sha, "{n}: {}", r.path);
        }
        // the folder tree that was removed whole comes back as folders, with the parents between them
        let tree = |name: &str| scan.candidates.iter().find(|c| c.kind == Kind::Folder && c.name == name);
        let (a, b, c) = (tree("a").expect("a"), tree("b").expect("b"), tree("c").expect("c"));
        assert_eq!((b.parent, c.parent), (a.ino, b.ino), "{n}");
        assert_eq!(tree("tree").and_then(|t| t.dir.clone()).as_deref(), Some(""), "{n}");
    }
}

/// An entry that was first in its 512 byte block of a folder lost its inode number when it was
/// unlinked (the name stays): an older copy of the directory block in the journal gives it back.
#[test]
fn a_cleared_entry_is_matched_through_the_gjournal_copy() {
    let Some(img) = image("u2gj-clean") else { return };
    let fs = open(&img);
    let scan = scan_of(&fs);
    // many/e030 is the first entry of the second block of the folder
    let r = rows(&img).into_iter().find(|r| r.path == "many/e030").expect("row");
    let c = of_row(&scan, &r).expect("candidate");
    assert_eq!((c.name.as_str(), c.name_known, c.state), ("e030", true, State::Recoverable));
    assert_eq!(c.dir.as_deref(), Some("/many"));
}

/// NetBSD clears the block list of a removed file, with a log or without. What stays are the names in
/// the slack of the folders (the removed entries merged one into another), so the volume without a log
/// gives names and times, never content, and the log volumes the same unless old inode blocks are left.
#[test]
fn netbsd_slack_names_match_their_inodes() {
    for n in ["nb2-clean", "nb1-clean"] {
        let Some(img) = image(n) else { continue };
        let fs = open(&img);
        let scan = scan_of(&fs);
        assert!(scan.journal.is_none(), "{n}");
        let mut named = Vec::new();
        for r in rows(&img) {
            let c = by_ino(&scan, r.ino).or_else(|| of_row(&scan, &r)).unwrap_or_else(|| panic!("{n}: {}", r.path));
            assert_eq!((c.state, c.origin, c.size), (State::MetadataOnly, Origin::Catalog, 0), "{n}: {}", r.path);
            assert!(c.dtime > 0 && c.mtime > 0, "{n}: {}", r.path);
            if c.name_known {
                assert_eq!(c.name, r.path.rsplit('/').next().unwrap_or(""), "{n}");
                assert_ne!(c.notes & NOTE_NAME_SLACK, 0, "{n}: {}", r.path);
                assert_eq!(c.dir.as_deref(), Some(dir_of(&r.path).as_str()), "{n}: {}", r.path);
                named.push(r.path);
            }
        }
        // an entry first in its 512 byte block keeps its name but loses its inode number
        assert!(!named.iter().any(|i: &String| i == "many/e030"), "{n}");
        assert!(named.iter().any(|i: &String| i == "gone/small") && named.iter().any(|i: &String| i == "many/e031"), "{n}");
    }
}

/// Where the WAPBL log still has the inode block of before the removal, the file comes back with the
/// block list of that copy (checked against the bitmaps), joined to the name from the slack.
#[test]
fn wapbl_old_inode_blocks_join_the_slack_names() {
    let mut recovered = 0;
    for n in ["nbw1-clean", "nbw2-clean", "nbw2-clean2", "nbw2-clean3"] {
        let Some(img) = image(n) else { continue };
        let fs = open(&img);
        let scan = scan_of(&fs);
        for r in rows(&img).iter().filter(|r| r.size > 0) {
            let Some(c) = of_row(&scan, r) else { continue };
            if c.state != State::Recoverable {
                continue;
            }
            recovered += 1;
            assert_eq!((c.origin, c.size, c.blocks_lost), (Origin::Log, r.size, 0), "{n}: {}", r.path);
            assert_ne!(c.notes & NOTE_FROM_JOURNAL, 0, "{n}: {}", r.path);
            if c.name_known && c.dir.is_some() && r.path == "gone/small" {
                assert_ne!(c.notes & NOTE_NAME_SLACK, 0, "{n}");
                assert_eq!(c.dir.as_deref(), Some("/gone"));
            }
        }
    }
    assert!(recovered > 0, "no WAPBL image gave a file back from the log");
}

/// With the files written over, a file that lost a block is never "recoverable", and a WAPBL volume
/// whose log was lapped keeps nothing of the old transactions it overwrote.
#[test]
fn wapbl_written_over_blocks_are_never_recoverable() {
    for n in ["nbw2-part", "nbw2-fill", "nbw1-part", "nbw1-fill"] {
        let Some(img) = image(n) else { continue };
        let fs = open(&img);
        let scan = scan_of(&fs);
        for r in rows(&img).iter().filter(|r| r.size > 0) {
            let Some(c) = of_row(&scan, r) else { continue };
            if c.blocks_lost > 0 {
                assert_ne!(c.state, State::Recoverable, "{n}: {}", r.path);
            }
        }
    }
}

/// FreeBSD UFS1 (plain, soft updates) clears block list, size and mode like UFS2 does; with the
/// soft updates journal the blocks and folder come back but not the size; with gjournal everything.
#[test]
fn freebsd_ufs1_leaves_what_ufs2_leaves() {
    for n in ["u1-clean", "u1-part", "u1su-clean"] {
        let Some(img) = image(n) else { continue };
        let fs = open(&img);
        let scan = scan_of(&fs);
        for r in rows(&img) {
            let c = by_ino(&scan, r.ino).unwrap_or_else(|| panic!("{n}: {}", r.path));
            assert_eq!((c.state, c.origin, c.size, c.name_known), (State::MetadataOnly, Origin::Catalog, 0, false), "{n}: {}", r.path);
        }
    }
    let Some(img) = image("u1j-clean") else { return };
    let fs = open(&img);
    let scan = scan_of(&fs);
    for r in rows(&img).iter().filter(|r| r.size > 0) {
        let c = by_ino(&scan, r.ino).unwrap_or_else(|| panic!("{}", r.path));
        assert_eq!((c.state, c.origin, c.blocks_lost), (State::Partial, Origin::Log, 0), "{}", r.path);
        assert!(c.size >= r.size && c.size < r.size + 32768, "{}: {} vs {}", r.path, c.size, r.size);
        let data = recover(&fs, c);
        // the data of the removed folder tree is zeros, the last file written never reached the disk
        if !r.path.starts_with("tree/") && r.path != "many/e039" {
            assert_eq!(sha256(&data[..r.size as usize]), r.sha, "{}", r.path);
        }
    }
}

/// The stored images are the ones MANIFEST.sha256 lists.
#[test]
fn the_images_match_the_manifest() {
    let dir = crate::tools::root("fixtures/undelete-ufs");
    let Ok(text) = std::fs::read_to_string(dir.join("MANIFEST.sha256")) else { return };
    for l in text.lines().filter(|l| !l.ends_with(".tar.xz")) {
        let (sum, name) = l.split_once("  ").expect("manifest line");
        let Ok(bytes) = std::fs::read(dir.join(name)) else {
            crate::strict::missing(name);
            continue;
        };
        assert_eq!(sha256(&bytes), sum, "{name}");
    }
}

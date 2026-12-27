//! Helpers shared by the recover-deleted tests of APFS, HFS+ and UFS.

use std::collections::BTreeMap;

use rawfscore::fs_ext4::undel::{Candidate, Kind, Scan, State, Step};
use rawfscore::undel_core::Undelete;
use rawfscore::undel_nat::NOTE_REUSE_UNKNOWN;
use sha2::Digest;

pub fn sha256(b: &[u8]) -> String {
    sha2::Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

pub fn scan_of(fs: &dyn Undelete) -> Scan {
    let mut go = |_: Step| true;
    fs.undelete_scan(&mut go).expect("scan")
}

/// The folder and name of a candidate, without the leading slash.
pub fn path_of(c: &Candidate) -> String {
    let dir = c.dir.as_deref().unwrap_or("?").trim_matches('/');
    if dir.is_empty() { c.name.clone() } else { format!("{dir}/{}", c.name) }
}

/// What `undelete_write` puts in a file for `c`.
pub fn recover(fs: &dyn Undelete, c: &Candidate) -> Vec<u8> {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("rawfs-undel-{}-{n}.out", std::process::id()));
    let mut f = std::fs::File::create(&path).expect("create out");
    fs.undelete_write(c, &mut f, &|| false, &mut |_| {}).expect("write out");
    drop(f);
    let data = std::fs::read(&path).expect("read out");
    let _ = std::fs::remove_file(&path);
    data
}

/// One line of a manifest of the images.
pub struct Row {
    pub deleted: bool,
    pub size: u64,
    pub sha: String,
}

/// `kind<TAB>path<TAB>size<TAB>sha` (macOS) or `kind|path|size|sha|ino` (FreeBSD) lines by path.
pub fn manifest(path: &std::path::Path) -> Option<BTreeMap<String, Row>> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(
        text.lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.split(['\t', '|']).collect();
                (f.len() >= 4 && (f[0] == "D" || f[0] == "K" || f[0] == "F")).then(|| {
                    (f[1].to_string(), Row { deleted: f[0] == "D", size: f[2].parse().unwrap_or(0), sha: f[3].to_string() })
                })
            })
            .collect(),
    )
}

/// Where the tool `name` is, if it is installed.
pub fn tool_if_present(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .chain(["/usr/sbin", "/sbin"].map(std::path::PathBuf::from))
        .map(|d| d.join(name))
        .find(|p| p.exists())
}

/// A tool that must be there when `RAWFS_REQUIRE_TOOLS` is set, else the test is skipped.
pub fn tool(name: &str) -> Option<std::path::PathBuf> {
    let found = tool_if_present(name);
    if found.is_none() {
        assert!(!crate::strict::required("RAWFS_REQUIRE_TOOLS"), "{name} missing (RAWFS_REQUIRE_TOOLS is set)");
        eprintln!("skipped: {name} not found");
    }
    found
}

/// Checks the copy of a file called recoverable. The bitmap cannot show that a
/// freed block was not written and freed again after the deletion (a log file
/// of the system does that now and then), so a copy that differs is allowed
/// only when the candidate carries the note that says so; `bad` counts them.
pub fn check_copy(fs: &dyn Undelete, c: &Candidate, size: u64, sha: &str, bad: &mut usize) {
    let p = path_of(c);
    let data = recover(fs, c);
    assert_eq!(data.len() as u64, size, "{p}: size of a recoverable file");
    if sha256(&data) != sha {
        assert_ne!(c.notes & NOTE_REUSE_UNKNOWN, 0, "{p}: a recoverable file that differs must say blocks may have been reused");
        *bad += 1;
    }
}

/// What the scan found of each deleted file, and the checks that hold for every image:
/// a candidate called recoverable has the content the manifest lists, give or take the
/// reuse that cannot be seen (at most 2 in 100 files).
pub fn judge_all(fs: &dyn Undelete, scan: &Scan, rows: &BTreeMap<String, Row>) -> BTreeMap<String, Vec<usize>> {
    let mut by_path: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let (mut total, mut bad) = (0usize, 0usize);
    for (i, c) in scan.candidates.iter().enumerate() {
        by_path.entry(path_of(c)).or_default().push(i);
        if c.kind != Kind::File || c.state != State::Recoverable {
            continue;
        }
        let Some(row) = rows.get(&path_of(c)) else { continue };
        total += 1;
        check_copy(fs, c, row.size, &row.sha, &mut bad);
    }
    assert!(bad * 50 <= total, "{bad} of {total} recoverable files differ");
    by_path
}

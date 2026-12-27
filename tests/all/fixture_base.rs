//! Unpacks the stored fixture tarballs once, before any test runs.
//!
//! Every filesystem family keeps its test images in `fixtures/<fs>/*.tar.xz`
//! (made once by the `gen` script next to them, never at test time). This
//! extracts them next to each other into `fixtures/`, the place the tests read
//! from. A stamp file per tarball (size and modification time) makes later
//! runs skip the work; tests whose image is not in the base skip themselves.

use std::process::Command;
use std::time::UNIX_EPOCH;

#[ctor::ctor(unsafe)]
fn extract_fixture_base() {
    let root = crate::tools::root("fixtures");
    let Ok(families) = std::fs::read_dir(&root) else {
        return;
    };
    // one thread per family: tarballs of one family may hold the same file
    std::thread::scope(|scope| {
        for family in families.flatten() {
            let root = &root;
            scope.spawn(move || extract_family(root, &family));
        }
    });
}

fn extract_family(root: &std::path::Path, family: &std::fs::DirEntry) {
    let Ok(files) = std::fs::read_dir(family.path()) else {
        return;
    };
    for file in files.flatten() {
        let tarball = file.path();
        let name = file.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".tar.xz") {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&tarball) else {
            continue;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let want = format!("{} {}", meta.len(), mtime);
        let stamp = root.join(format!(
            ".stamp-{}-{}",
            family.file_name().to_string_lossy(),
            name
        ));
        if std::fs::read_to_string(&stamp).is_ok_and(|s| s == want) {
            continue;
        }
        let out = Command::new("tar")
            .arg("-xvJf")
            .arg(&tarball)
            .arg("-C")
            .arg(root)
            .output();
        let ok = out.as_ref().is_ok_and(|o| o.status.success());
        if let Ok(o) = &out {
            punch_zeros(root, &String::from_utf8_lossy(&o.stdout));
            eprint!("{}", String::from_utf8_lossy(&o.stderr));
        }
        if ok {
            let _ = std::fs::write(&stamp, want);
        } else {
            eprintln!("fixtures: could not extract {}", tarball.display());
        }
    }
}

/// tar writes every zero of an image; freeing them keeps the whole base to a
/// few GB of disk instead of tens (it would not fit a CI runner).
fn punch_zeros(root: &std::path::Path, names: &str) {
    if !cfg!(target_os = "linux") {
        return;
    }
    for name in names.lines() {
        let file = root.join(name);
        if std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file() && m.len() > 1 << 16) {
            let _ = Command::new("fallocate").arg("-d").arg(&file).status();
        }
    }
}

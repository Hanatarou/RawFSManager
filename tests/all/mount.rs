//! What the Explorer mount reads from a volume: listings with safe, unique,
//! stable names, and file data by ranges, from threads of its own. Image made
//! on the spot; skipped when e2fsprogs is not installed.

#![cfg(unix)]

use crate::tools::{ext4_image, have};
use std::process::Command;

use rawfscore::App;
use rawfscore::app::Access;
use std::sync::{Arc, Mutex};

#[test]
fn mount_source_lists_and_reads_ranges() {
    if !have("mkfs.ext4") {
        return;
    }
    let base = std::env::temp_dir().join(format!("rawfs-mount-{}", std::process::id()));
    let tree = base.join("tree");
    std::fs::create_dir_all(tree.join("d/sub")).expect("tree");
    let data: Vec<u8> = (0..9_000_000u32).map(|i| (i % 253) as u8).collect();
    std::fs::write(tree.join("d/sub/big.bin"), &data).expect("file");
    std::fs::write(tree.join("d/a.txt"), b"lower").expect("file");
    std::fs::write(tree.join("d/A.txt"), b"upper").expect("file");
    std::fs::write(tree.join("d/con"), b"device name").expect("file");
    std::os::unix::fs::symlink("a.txt", tree.join("d/link")).expect("link");
    let image = base.join("mount.img");
    ext4_image(&image, &tree, 48);

    let mut app = App::default();
    app.source_path = image.to_string_lossy().into_owned();
    app.open_source();
    let source = Arc::new(app.reader_source().expect("source"));
    source.check().expect("check");

    let root = source.list("/").expect("root");
    assert!(root.iter().any(|e| e.name == "d" && e.is_dir));
    let listed = source.list("/d").expect("d");
    assert!(!listed.iter().any(|e| e.name == "link"), "links are left out");
    let mut lower: Vec<String> = listed.iter().map(|e| e.name.to_lowercase()).collect();
    lower.sort();
    lower.dedup();
    assert_eq!(lower.len(), listed.len(), "names collide: {listed:?}");
    assert!(!listed.iter().any(|e| e.name.eq_ignore_ascii_case("con")), "reserved name kept");
    assert_eq!(listed, source.list("/d").expect("again"), "the same names every time");

    let sub = source.list("/d/sub").expect("sub");
    let big = &sub[0];
    assert_eq!((big.size, big.is_dir), (data.len() as u64, false));

    // Ranges from several threads at once, each on a reader of its own.
    let handles: Vec<_> = (0..4u64)
        .map(|t| {
            let source = source.clone();
            let src = big.src.clone();
            let expect = data.clone();
            std::thread::spawn(move || {
                let off = 1_000_003 * t + 4096;
                let mut buf = vec![0u8; 3_000_000];
                let n = source.read(&src, off, &mut buf).expect("read");
                assert_eq!(n, buf.len());
                assert_eq!(&buf[..], &expect[off as usize..off as usize + n]);
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread");
    }
    // Past the end: short read, then nothing.
    let mut buf = vec![0u8; 1000];
    let tail = data.len() as u64 - 100;
    assert_eq!(source.read(&big.src, tail, &mut buf).expect("tail"), 100);
    assert_eq!(source.read(&big.src, data.len() as u64, &mut buf).expect("eof"), 0);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn mount_changes_reach_the_volume() {
    if !have("mkfs.ext4") {
        return;
    }
    let base = std::env::temp_dir().join(format!("rawfs-mount-w-{}", std::process::id()));
    let tree = base.join("tree");
    std::fs::create_dir_all(tree.join("d")).expect("tree");
    std::fs::write(tree.join("d/old.txt"), b"old").expect("file");
    std::fs::write(tree.join("d/keep.txt"), b"keep").expect("file");
    let image = base.join("mount.img");
    ext4_image(&image, &tree, 48);

    let mut app = App::default();
    app.source_path = image.to_string_lossy().into_owned();
    app.write_mode = true;
    app.open_source();
    assert!(app.can_write(), "the volume must be open for writing");
    // The window hands the volume over: the view now owns the engine.
    let lines: Arc<Mutex<Vec<(rawfscore::LogKind, String)>>> = Arc::default();
    let sink = {
        let lines = Arc::clone(&lines);
        Box::new(move |l: Vec<(rawfscore::LogKind, String)>| lines.lock().expect("lines").extend(l))
    };
    let source = app.hand_over(Access::Write, sink).expect("source");
    assert!(!app.can_write(), "the window no longer holds the writer");
    assert!(source.writable());
    let wait = std::time::Duration::from_secs(5);

    // A new folder with a new file in it, then the file replaced.
    source.make_dir("/d/new").expect("mkdir");
    let local = base.join("host.txt");
    std::fs::write(&local, b"hello from explorer").expect("host file");
    source.put("/d/new/f.txt", local.clone()).expect("put");
    std::fs::write(&local, b"second version").expect("host file");
    source.put("/d/new/f.txt", local).expect("replace");
    let mut buf = [0u8; 64];
    let n = source.read("/d/new/f.txt", 0, &mut buf).expect("read");
    assert_eq!(&buf[..n], b"second version");

    // Rename, move into another folder, delete.
    source.rename("/d/old.txt", "/d/renamed.txt", wait).expect("rename");
    source.rename("/d/renamed.txt", "/d/new/moved.txt", wait).expect("move");
    let names: Vec<String> = source.list("/d").expect("list").into_iter().map(|e| e.name).collect();
    assert!(names.contains(&"keep.txt".to_string()) && names.contains(&"new".to_string()));
    assert!(!names.contains(&"old.txt".to_string()) && !names.contains(&"renamed.txt".to_string()));
    let inner: Vec<String> = source.list("/d/new").expect("list").into_iter().map(|e| e.name).collect();
    assert!(inner.contains(&"moved.txt".to_string()) && inner.contains(&"f.txt".to_string()));
    // A name that is taken is refused and nothing changes.
    assert!(source.rename("/d/keep.txt", "/d/new/f.txt", wait).is_err());
    // A folder that still holds something is not emptied behind the back.
    assert!(source.delete("/d/new", wait).is_err());
    source.delete("/d/new/f.txt", wait).expect("delete file");
    source.delete("/d/new/moved.txt", wait).expect("delete file");
    source.delete("/d/new", wait).expect("delete folder");
    let names: Vec<String> = source.list("/d").expect("list").into_iter().map(|e| e.name).collect();
    assert!(!names.contains(&"new".to_string()));

    // Every change made a line for the log; only the two refused ones are errors.
    let errors = lines.lock().expect("lines").iter().filter(|(k, _)| matches!(k, rawfscore::LogKind::Err)).count();
    assert_eq!(errors, 2, "only the two refused changes are errors");
    assert!(lines.lock().expect("lines").len() > 2);

    // A window that was not in write mode hands over a reader: every change is refused.
    let mut ro_app = App::default();
    ro_app.source_path = image.to_string_lossy().into_owned();
    ro_app.open_source();
    let ro = ro_app.hand_over(Access::Read, Box::new(|_| {})).expect("source");
    assert!(!ro.writable());
    assert!(ro.make_dir("/d/x").is_err());
    drop(ro);

    // The volume is sound for the program that judges ext4.
    drop(source);
    if have("e2fsck") {
        let out = Command::new("e2fsck").args(["-fn"]).arg(&image).output().expect("e2fsck");
        assert!(out.status.success(), "e2fsck: {}", String::from_utf8_lossy(&out.stdout));
    }
    let _ = std::fs::remove_dir_all(&base);
}

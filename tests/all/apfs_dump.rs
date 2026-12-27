//! `APFS_DUMP=image cargo test --test all apfs_dump -- --nocapture` prints
//! the records of an image (diagnostic, does nothing otherwise).
//! `APFS_DUMP_PASS` unlocks an encrypted volume first, `APFS_DUMP_OFF` is the
//! byte offset of the container inside the image.

use rawfscore::fs_core::FileSystem;

#[test]
fn apfs_dump() {
    if let Ok(p) = std::env::var("APFS_DUMP") {
        let off: u64 = std::env::var("APFS_DUMP_OFF").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let src = rawfscore::disk::FileSource::open(&p).expect("open image");
        let mut fs = rawfscore::fs_apfs::ApfsFs::open(Box::new(src), off, false).expect("open");
        if let Ok(pass) = std::env::var("APFS_DUMP_PASS") {
            let part = fs.locked().remove(0);
            fs.unlock(&part.id, &pass).expect("unlock");
        }
        println!("{}", fs.debug_dump());
    }
}

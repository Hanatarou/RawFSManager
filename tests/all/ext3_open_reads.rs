//! Opening an ext3 volume for writing reads its journal map once: a journal
//! of 16384 blocks used to cost about 32000 reads (minutes on a slow disk).

use std::io;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rawfscore::disk::{DiskSource, FileSource};
use rawfscore::fs_ext4::{Ext4Fs, OpenOptions};

struct Counted(FileSource, Arc<AtomicUsize>);

impl DiskSource for Counted {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.1.fetch_add(1, Ordering::Relaxed);
        self.0.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        self.0.write_at(offset, buf)
    }
    fn flush(&self) -> io::Result<()> {
        self.0.flush()
    }
    fn size(&self) -> io::Result<u64> {
        self.0.size()
    }
}

#[test]
fn ext3_journal_map_is_read_once() {
    if Command::new("mke2fs").arg("-V").output().is_err() {
        assert!(!crate::strict::required("RAWFS_REQUIRE_TOOLS"), "mke2fs missing");
        return;
    }
    let path = std::env::temp_dir().join(format!("ext3-open-{}.img", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(10 << 30).unwrap();
    drop(file);
    let made = Command::new("mke2fs")
        .args(["-q", "-t", "ext3", "-F"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(made.success());
    let reads = Arc::new(AtomicUsize::new(0));
    let src = Counted(
        FileSource::open_rw(path.to_str().unwrap()).unwrap(),
        reads.clone(),
    );
    let opts = OpenOptions {
        allow_dirty: false,
        writable: true,
    };
    let fs = Ext4Fs::open(Box::new(src), 0, &opts);
    let n = reads.load(Ordering::Relaxed);
    std::fs::remove_file(&path).ok();
    assert!(fs.is_ok(), "open: {:?}", fs.err());
    assert!(n < 600, "{n} reads to open an ext3 volume for writing");
}

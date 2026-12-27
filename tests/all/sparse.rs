//! Copies of test images. The images are mostly holes; `std::fs::copy` writes
//! the holes out as zeros, which for a power-cut test (one copy per cut) costs
//! far more than the test itself. This copies only the data.

use std::io;
use std::path::Path;

/// `std::fs::copy` that keeps the holes of `from`.
#[cfg(target_os = "linux")]
pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<u64> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;

    const SEEK_DATA: i32 = 3;
    const SEEK_HOLE: i32 = 4;
    const ENXIO: i32 = 6;
    unsafe extern "C" {
        fn lseek64(fd: i32, offset: i64, whence: i32) -> i64;
    }

    let source = std::fs::File::open(from)?;
    let meta = source.metadata()?;
    let target = std::fs::File::create(to)?;
    target.set_len(meta.len())?;
    let seek = |at: u64, whence: i32| {
        // SAFETY: lseek64 takes no pointers; the descriptor is open while
        // `source` lives.
        let found = unsafe { lseek64(source.as_raw_fd(), at as i64, whence) };
        u64::try_from(found).map_err(|_| io::Error::last_os_error())
    };
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0;
    while at < meta.len() {
        let data = match seek(at, SEEK_DATA) {
            Ok(data) => data,
            // Only a hole is left.
            Err(e) if e.raw_os_error() == Some(ENXIO) => break,
            Err(e) => return Err(e),
        };
        let end = seek(data, SEEK_HOLE)?;
        let mut p = data;
        while p < end {
            let n = buf.len().min((end - p) as usize);
            source.read_exact_at(&mut buf[..n], p)?;
            target.write_all_at(&buf[..n], p)?;
            p += n as u64;
        }
        at = end;
    }
    Ok(meta.len())
}

#[cfg(not(target_os = "linux"))]
pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<u64> {
    std::fs::copy(from, to)
}

/// `std::fs::write` for an image: the file ends up with exactly `data`, but
/// blocks of zeros stay holes, and a file that already has that length (the
/// image of the round before) only has its differing blocks rewritten.
pub fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};

    const BLOCK: usize = 64 << 10;
    let (path, data) = (path.as_ref(), data.as_ref());
    let same_length = std::fs::metadata(path).is_ok_and(|m| m.len() == data.len() as u64);
    let mut file = if same_length {
        std::fs::OpenOptions::new().read(true).write(true).open(path)?
    } else {
        let file = std::fs::File::create(path)?;
        file.set_len(data.len() as u64)?;
        file
    };
    let zeros = [0u8; BLOCK];
    let mut old = vec![0u8; BLOCK];
    for (i, block) in data.chunks(BLOCK).enumerate() {
        let at = SeekFrom::Start((i * BLOCK) as u64);
        let keep = if same_length {
            file.seek(at)?;
            file.read_exact(&mut old[..block.len()])?;
            old[..block.len()] == *block
        } else {
            *block == zeros[..block.len()]
        };
        if !keep {
            file.seek(at)?;
            file.write_all(block)?;
        }
    }
    Ok(())
}

/// `gunzip -c gz > to`, leaving the blocks of zeros as holes.
pub fn gunzip_to(gz: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let mut child = std::process::Command::new("gunzip")
        .arg("-c")
        .arg(gz.as_ref())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut out = child.stdout.take().ok_or_else(|| io::Error::other("no pipe"))?;
    let mut file = std::fs::File::create(to)?;
    let mut buf = vec![0u8; 64 << 10];
    let mut length = 0u64;
    loop {
        let mut n = 0;
        while n < buf.len() {
            match out.read(&mut buf[n..])? {
                0 => break,
                got => n += got,
            }
        }
        if n == 0 {
            break;
        }
        if buf[..n].iter().any(|&b| b != 0) {
            file.seek(SeekFrom::Start(length))?;
            file.write_all(&buf[..n])?;
        }
        length += n as u64;
    }
    file.set_len(length)?;
    if !child.wait()?.success() {
        return Err(io::Error::other("gunzip failed"));
    }
    Ok(())
}

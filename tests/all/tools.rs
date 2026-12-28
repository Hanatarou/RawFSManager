//! What the tests that drive external tools or build patterned data share.
use rawfscore::disk::{DiskSource, FileSource};
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::process::{Command, Stdio};

/// Whether the tool `t` is installed; a missing one is a skip, unless
/// `RAWFS_REQUIRE_TOOLS` is set, which makes it a failure. Installed means
/// that it starts: several of these tools refuse `--version` and exit with an
/// error.
pub fn have(t: &str) -> bool {
    let ok = Command::new(t)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    if !ok {
        assert!(!crate::strict::required("RAWFS_REQUIRE_TOOLS"), "{t} is required (RAWFS_REQUIRE_TOOLS)");
        eprintln!("skipping: {t} not installed");
    }
    ok
}

/// `n` bytes of a xorshift sequence from `seed`.
pub fn pattern(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2654435761).wrapping_add(12345);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 11) as u8
        })
        .collect()
}

/// `len` bytes of a linear congruential sequence from `seed`.
pub fn pattern_lcg(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(12345);
    (0..len)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 24) as u8
        })
        .collect()
}

/// Makes `image` (`mib` MiB) an ext4 volume holding the files of `tree`.
#[cfg(unix)]
pub fn ext4_image(image: &Path, tree: &Path, mib: u64) {
    std::fs::File::create(image).and_then(|f| f.set_len(mib << 20)).expect("image");
    let made = Command::new("mkfs.ext4")
        .args(["-q", "-F", "-d"])
        .arg(tree)
        .arg(image)
        .status()
        .expect("mkfs")
        .success();
    assert!(made);
}

/// A disk in memory, shared between its clones.
#[derive(Clone)]
pub struct Mem(Arc<Mutex<Vec<u8>>>);

impl Mem {
    pub fn new(size: usize) -> Mem {
        Mem(Arc::new(Mutex::new(vec![0; size])))
    }
    pub fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
    pub fn put(&self, at: u64, data: &[u8]) {
        self.0.lock().unwrap()[at as usize..at as usize + data.len()].copy_from_slice(data);
    }
    pub fn get(&self, at: u64, len: usize) -> Vec<u8> {
        self.0.lock().unwrap()[at as usize..at as usize + len].to_vec()
    }
}

impl DiskSource for Mem {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let g = self.0.lock().unwrap();
        if offset as usize >= g.len() {
            return Ok(0);
        }
        let n = buf.len().min(g.len() - offset as usize);
        buf[..n].copy_from_slice(&g[offset as usize..offset as usize + n]);
        Ok(n)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let mut g = self.0.lock().unwrap();
        if offset as usize + buf.len() > g.len() {
            return Err(io::Error::other("past the end"));
        }
        g[offset as usize..offset as usize + buf.len()].copy_from_slice(buf);
        Ok(buf.len())
    }
    fn size(&self) -> io::Result<u64> {
        Ok(self.0.lock().unwrap().len() as u64)
    }
}

/// A UUID of 32 characters in the dashed form LVM writes (6-4-4-4-4-4-6).
pub fn dashed(u: &str) -> String {
    let mut out = String::new();
    let mut at = 0;
    for (i, n) in [6, 4, 4, 4, 4, 4, 6].iter().enumerate() {
        if i > 0 {
            out.push('-');
        }
        out.push_str(&u[at..at + n]);
        at += n;
    }
    out
}

/// All the bytes of `src`.
pub fn read_all(src: &dyn DiskSource) -> Vec<u8> {
    let n = src.size().unwrap() as usize;
    let mut v = vec![0u8; n];
    rawfscore::disk::read_exact_at(src, 0, &mut v).unwrap();
    v
}

/// Opens an image file as a source, read-only or for writing.
pub fn open_image(path: &Path, rw: bool) -> Box<dyn DiskSource> {
    let p = path.to_str().expect("a path of text");
    Box::new(if rw { FileSource::open_rw(p) } else { FileSource::open(p) }.expect("open the image"))
}

/// Runs `cryptsetup` with `args`, the passphrase on its input; whether it
/// succeeded and what it printed (output and errors together).
pub fn cryptsetup(args: &[&str], pass: &[u8]) -> (bool, Vec<u8>) {
    cryptsetup_at("cryptsetup", args, pass)
}

/// [`cryptsetup`] with the program at `program`.
pub fn cryptsetup_at(program: &str, args: &[&str], pass: &[u8]) -> (bool, Vec<u8>) {
    use std::io::Write;
    let mut c = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(pass).unwrap();
    let o = c.wait_with_output().unwrap();
    let mut out = o.stdout;
    out.extend_from_slice(&o.stderr);
    (o.status.success(), out)
}

/// Skips a test whose tool is missing, or fails it with `RAWFS_REQUIRE_TOOLS`.
pub fn tool_missing(tool: &str) {
    eprintln!("skipping: {tool} not installed");
    assert!(
        !crate::strict::required("RAWFS_REQUIRE_TOOLS"),
        "{tool} missing (RAWFS_REQUIRE_TOOLS is set)"
    );
}

/// The SHA-256 of `b` in lowercase hex.
pub fn sha256(b: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// `n` bytes of the xorshift stream of `seed`.
pub fn rnd(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// A reflected CRC-32 with the polynomial `poly`, no final inversion, bit by
/// bit, continuing from `c`.
fn crc32_bitwise(poly: u32, mut c: u32, data: &[u8]) -> u32 {
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ poly } else { c >> 1 };
        }
    }
    c
}

/// LVM's CRC: the reflected CRC-32.
pub fn lvm_crc(c: u32, data: &[u8]) -> u32 {
    crc32_bitwise(0xEDB8_8320, c, data)
}

/// CRC-32C without the inversions.
pub fn crc32c_raw(c: u32, data: &[u8]) -> u32 {
    crc32_bitwise(0x82F6_3B78, c, data)
}

/// An application with the source at `path` opened (for writing when asked).
pub fn open_app(path: &Path, write: bool) -> rawfscore::App {
    let mut app = rawfscore::App::default();
    app.source_path = path.to_string_lossy().into_owned();
    app.write_mode = write;
    app.open_source();
    app
}

/// A path inside the project (fixtures, tools): `rel` under the folder of
/// the package.
pub fn root(rel: impl AsRef<Path>) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)
}

//! Forensic image containers (E01, Ex01, AFF, AFM, AFF4): the disk inside
//! reads back byte for byte (SHA-256 against the manifest and against the
//! real tools), damage is an error that names the format, hostile files never
//! panic, and nothing can be written.

use rawfscore::fs_core::hex;
use crate::tools::tool_missing;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::data::Rng;
use rawfscore::disk::{DiskSource, FileSource};
use rawfscore::fs_core::FileSystem;
use rawfscore::fs_ext4::{Ext4Fs, OpenOptions};
use sha2::{Digest, Sha256};

fn dir() -> PathBuf {
    crate::tools::root("fixtures/container-forensic")
}

fn fixture(name: &str) -> Option<PathBuf> {
    let p = dir().join(name);
    p.exists().then_some(p)
}

/// `(sha256, image name)` of every image in the family.
fn disks() -> Vec<(String, String)> {
    let Ok(text) = std::fs::read_to_string(dir().join("disks.sha256")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| l.split_once("  "))
        .map(|(h, n)| (h.to_string(), n.to_string()))
        .collect()
}

fn open(p: &Path) -> std::io::Result<FileSource> {
    FileSource::open(p.to_str().unwrap())
}

/// Reads the whole disk in 1 MiB steps and hashes it.
fn disk_hash(src: &FileSource) -> std::io::Result<String> {
    let size = src.size()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0u64;
    while at < size {
        let n = ((size - at) as usize).min(buf.len());
        let got = src.read_at(at, &mut buf[..n])?;
        if got == 0 {
            return Err(std::io::Error::other("short read"));
        }
        h.update(&buf[..got]);
        at += got as u64;
    }
    Ok(hex(&h.finalize()))
}

static UNIQUE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A scratch folder, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Scratch {
        let p = std::env::temp_dir().join(format!(
            "rawfs-forensic-{}-{}",
            std::process::id(),
            UNIQUE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Scratch(p)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The format named by an error message: E01 (also Ex01), AFF or AFF4.
fn names_format(msg: &str) -> bool {
    msg.contains("E01") || msg.contains("Ex01") || msg.contains("AFF")
}

// ---------------------------------------------------------------- (a) hashes

#[test]
fn every_image_reads_to_the_manifest_hash() {
    let all = disks();
    if all.is_empty() {
        eprintln!("skipping: the forensic fixtures are not extracted");
        return;
    }
    for (want, name) in &all {
        let p = fixture(name).unwrap_or_else(|| panic!("{name} is listed but missing"));
        let src = open(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
        let format = src.container_format().unwrap_or_else(|| panic!("{name} is not a container"));
        assert!(
            format.starts_with("E01") || format.starts_with("AFF"),
            "{name}: format {format}"
        );
        assert_eq!(&disk_hash(&src).unwrap_or_else(|e| panic!("{name}: {e}")), want, "{name}");
    }
}

/// The real tools read the same bytes: ewfexport (E01 files of libewf 2014,
/// which cannot read Ex01) and affcat. The AFF4 volumes that pyaff4 can read
/// go through tools/aff4_judge.py.
#[test]
fn the_real_tools_agree() {
    let mut judged = 0;
    for (want, name) in disks() {
        let Some(p) = fixture(&name) else { continue };
        let path = p.to_str().unwrap();
        let got = if name.starts_with("e01-") {
            let s = Scratch::new();
            let out = s.0.join("out");
            let ok = Command::new("ewfexport")
                .args(["-u", "-f", "raw", "-t", out.to_str().unwrap(), path])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            match ok {
                Err(_) => return tool_missing("ewfexport"),
                Ok(st) => assert!(st.success(), "ewfexport failed on {name}"),
            }
            let raw = std::fs::read(s.0.join("out.raw")).unwrap();
            hex(&Sha256::digest(&raw))
        } else if name.starts_with("aff-") {
            let cat = Command::new("affcat").arg(path).stderr(Stdio::null()).output();
            match cat {
                Err(_) => return tool_missing("affcat"),
                Ok(o) => {
                    assert!(o.status.success(), "affcat failed on {name}");
                    hex(&Sha256::digest(&o.stdout))
                }
            }
        } else if matches!(
            name.as_str(),
            "aff4-map-zlib.aff4"
                | "aff4-map-snappy.aff4"
                | "aff4-map-stored.aff4"
                | "aff4-map-snappy-zip64.aff4"
                | "aff4-symbolic-zlib.aff4"
        ) {
            let script = crate::tools::root("tools/aff4_judge.py");
            let have = Command::new("python3")
                .args(["-I", "-c", "import pyaff4"])
                .stderr(Stdio::null())
                .status();
            if !have.is_ok_and(|s| s.success()) {
                tool_missing("pyaff4");
                continue;
            }
            let o = Command::new("python3")
                .arg("-I")
                .arg(&script)
                .arg(path)
                .stderr(Stdio::null())
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.lines().last().and_then(|l| l.split(' ').nth(1)).unwrap_or("").to_string()
        } else {
            continue;
        };
        assert_eq!(got, want, "the judge reads {name} differently");
        let ours = disk_hash(&open(&p).unwrap()).unwrap();
        assert_eq!(ours, got, "{name}: this reader differs from the judge");
        judged += 1;
    }
    eprintln!("judged {judged} images");
}

// ---------------------------------------------------------- (b) the filesystem

#[test]
fn ext4_reads_through_every_container() {
    let all = disks();
    let Ok(files) = std::fs::read_to_string(dir().join("files.sha256")) else {
        eprintln!("skipping: the forensic fixtures are not extracted");
        return;
    };
    let raw = disk_hash(&open(&dir().join("raw.img")).unwrap()).unwrap();
    let mut opened = 0;
    for (want, name) in &all {
        if *want != raw {
            continue;
        }
        let p = fixture(name).unwrap();
        let fs = Ext4Fs::open(
            Box::new(open(&p).unwrap()),
            0,
            &OpenOptions { allow_dirty: false, writable: false },
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        for line in files.lines() {
            let mut f = line.split("  ");
            let (Some(sha), Some(size), Some(path)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            let data = fs
                .read_file_all(&format!("/{path}"), 1 << 24)
                .unwrap_or_else(|e| panic!("{name} {path}: {e}"));
            assert_eq!(data.len().to_string(), size.trim(), "{name} {path}");
            assert_eq!(hex(&Sha256::digest(&data)), sha, "{name} {path}");
        }
        opened += 1;
    }
    assert!(opened >= 25, "only {opened} images carried the ext4 disk");
}

// ------------------------------------------------------------------ (c) damage

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|p| p + from)
}

fn copy_with(name: &str, s: &Scratch, edit: impl FnOnce(&mut Vec<u8>)) -> PathBuf {
    let mut data = std::fs::read(fixture(name).unwrap()).unwrap();
    edit(&mut data);
    let p = s.0.join(name);
    crate::sparse::write(&p, data).unwrap();
    p
}

/// What reading the whole disk of a damaged copy gives: an error naming the
/// format, either when opening or when reading.
fn must_fail(p: &Path, what: &str) {
    let err = match open(p) {
        Err(e) => e,
        Ok(src) => match disk_hash(&src) {
            Err(e) => e,
            Ok(_) => panic!("{what}: damage went unnoticed"),
        },
    };
    let msg = err.to_string();
    assert!(names_format(&msg), "{what}: the error does not name the format: {msg}");
    assert!(!msg.contains(p.to_str().unwrap()), "{what}: the error holds a path");
}

#[test]
fn a_flipped_byte_inside_a_chunk_is_an_error() {
    if fixture("raw.img").is_none() {
        return;
    }
    let s = Scratch::new();
    // E01 v1: the first bytes after the descriptor of the "sectors" section.
    for name in ["e01-encase6-fast.E01", "e01-encase6-best.E01", "e01-encase4.E01", "e01-ftk.E01"] {
        let p = copy_with(name, &s, |d| {
            let at = find(d, b"sectors\0", 0).expect("sectors section") + 76 + 8;
            d[at] ^= 0x55;
        });
        must_fail(&p, name);
    }
    // Ex01: the first chunk follows the 32 byte file header.
    for name in ["ex01-dense-deflate.Ex01", "ex01-dense-none.Ex01"] {
        let p = copy_with(name, &s, |d| d[32 + 6] ^= 0x55);
        must_fail(&p, name);
    }
    // Ex01 with bzip2 chunks (block and stream checksums): the middle of the file
    let p = copy_with("ex01-dense-bzip2.Ex01", &s, |d| {
        let at = d.len() / 2;
        d[at] ^= 0x55;
    });
    must_fail(&p, "ex01-dense-bzip2.Ex01");
    // AFF: inside the data of the first page.
    for name in ["aff-zlib-64k.aff", "aff-zlib-16m.aff", "aff-plain-64k.aff"] {
        let p = copy_with(name, &s, |d| {
            let at = find(d, b"page0", 0).expect("page0") + 5 + 6;
            d[at] ^= 0x55;
        });
        let src = open(&p);
        // plain pages have no checksum of their own: they are only compared
        // when the page hash is checked, so only the compressed ones must fail
        if name.contains("plain") {
            assert!(src.is_ok(), "{name}");
        } else {
            must_fail(&p, name);
        }
    }
    // AFF4: inside the first bevy (the zip checksum of the member).
    for name in ["aff4-map-zlib.aff4", "aff4-map-snappy.aff4", "aff4-direct-zlib.aff4"] {
        let p = copy_with(name, &s, |d| {
            let mut from = 0;
            let at = loop {
                let pos = find(d, b"00000000", from).expect("first bevy");
                let rest = &d[pos + 8..];
                if !rest.starts_with(b".index") && pos >= 30 {
                    break pos;
                }
                from = pos + 8;
            };
            let lh = (0..at).rev().find(|&i| d[i..].starts_with(b"PK\x03\x04")).unwrap();
            let nl = u16::from_le_bytes([d[lh + 26], d[lh + 27]]) as usize;
            let el = u16::from_le_bytes([d[lh + 28], d[lh + 29]]) as usize;
            d[lh + 30 + nl + el + 10] ^= 0x55;
        });
        must_fail(&p, name);
    }
}

#[test]
fn a_flipped_byte_in_a_table_is_an_error() {
    if fixture("raw.img").is_none() {
        return;
    }
    let s = Scratch::new();
    for name in ["e01-encase6-fast.E01", "e01-smart.s01", "e01-encase2.E01"] {
        let p = copy_with(name, &s, |d| {
            let at = find(d, b"table\0", 0).expect("table section") + 76 + 24 + 1;
            d[at] ^= 0x55;
        });
        must_fail(&p, name);
    }
}

// ------------------------------------------------------------ (d) hostile files

/// Opens a mutated file and reads from it; whatever happens, no panic.
fn poke(p: &Path) {
    let Ok(src) = open(p) else { return };
    let Ok(size) = src.size() else { return };
    let mut buf = vec![0u8; 1 << 16];
    for at in [0, 1024, size / 2, size.saturating_sub(4096), size.saturating_sub(1)] {
        let _ = src.read_at(at, &mut buf);
    }
    for i in 0..48u64 {
        let _ = src.read_at(i * 65536 + 7, &mut buf);
    }
}

#[test]
fn hostile_files_never_panic() {
    let names = [
        "e01-encase6-fast.E01",
        "e01-encase2.E01",
        "e01-smart.s01",
        "e01-ewf.e01",
        "ex01-dense-deflate.Ex01",
        "ex01-dense-none.Ex01",
        "ex01-dense-bzip2.Ex01",
        "ex01-deflate.Ex01",
        "aff-zlib-64k.aff",
        "aff-lzma-64k.aff",
        "aff-meta.afm",
        "aff4-map-zlib.aff4",
        "aff4-map-snappy-zip64.aff4",
        "aff4-direct-lz4.aff4",
        "aff4-gaps-zlib.aff4",
    ];
    if fixture("raw.img").is_none() {
        return;
    }
    let s = Scratch::new();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    if let Some(raw) = fixture("aff-meta.000") {
        crate::sparse::copy(raw, s.0.join("aff-meta.000")).unwrap();
    }
    for name in names {
        let original = std::fs::read(fixture(name).unwrap()).unwrap();
        let target = s.0.join(name);
        for round in 0..70 {
            let mut d = original.clone();
            match round % 5 {
                0 => d.truncate(rng.pick(d.len())),
                1 => {
                    let at = rng.pick(d.len().min(4096));
                    d[at] ^= 1 << rng.pick(8);
                }
                2 => {
                    let at = rng.pick(d.len());
                    d[at] ^= 1 << rng.pick(8);
                }
                3 => {
                    let at = rng.pick(d.len().min(2048));
                    let end = (at + 64).min(d.len());
                    d[at..end].fill(if round % 2 == 0 { 0 } else { 0xff });
                }
                _ => {
                    // a random 32 bit value over a header field
                    let at = rng.pick(d.len().saturating_sub(4).clamp(1, 2048));
                    d[at..at + 4].copy_from_slice(&(rng.next() as u32).to_le_bytes());
                }
            }
            crate::sparse::write(&target, &d).unwrap();
            poke(&target);
        }
    }
}

// ------------------------------------------------------------------ (e) writes

#[test]
fn writes_are_refused_naming_the_format() {
    for (name, format) in [
        ("e01-encase6-fast.E01", "E01"),
        ("ex01-dense-none.Ex01", "E01"),
        ("aff-zlib-64k.aff", "AFF"),
        ("aff-meta.afm", "AFF"),
        ("aff4-map-zlib.aff4", "AFF4"),
    ] {
        let Some(p) = fixture(name) else { continue };
        let before = std::fs::read(&p).unwrap();
        let src = FileSource::open_rw(p.to_str().unwrap()).unwrap();
        let err = src.write_at(0, b"x").expect_err(name);
        let msg = err.to_string();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{name}");
        assert!(msg.starts_with(&format!("{format}: ")), "{name}: {msg}");
        assert!(msg.contains("read-only"), "{name}: {msg}");
        assert!(src.write_at(1 << 20, &[0u8; 4096]).is_err(), "{name}");
        drop(src);
        assert_eq!(before, std::fs::read(&p).unwrap(), "{name} changed");
    }
}

// ------------------------------------------------------------------- refusals

fn adler(d: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in d {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn open_error(p: &Path) -> String {
    match open(p) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("{} opened", p.display()),
    }
}

#[test]
fn encrypted_and_unsupported_images_are_refused_by_name() {
    if fixture("raw.img").is_none() {
        return;
    }
    let s = Scratch::new();
    // Ex01 with a compression method nobody defined: the method in the file header
    let p = copy_with("ex01-dense-none.Ex01", &s, |d| d[10] = 9);
    let m = open_error(&p);
    assert!(m.contains("compression method"), "{m}");
    assert!(names_format(&m), "{m}");
    // Ex01 with the encrypted flag on its last section (descriptor checksum fixed)
    let p = copy_with("ex01-dense-deflate.Ex01", &s, |d| {
        let at = d.len() - 64;
        d[at + 4] |= 2;
        let sum = adler(&d[at..at + 60]);
        d[at + 60..at + 64].copy_from_slice(&sum.to_le_bytes());
    });
    let m = open_error(&p);
    assert!(m.contains("E01 encryption"), "{m}");
    // AFF with encrypted pages
    let m = open_error(&fixture("aff-encrypted.aff").unwrap());
    assert!(m.contains("AFF encryption"), "{m}");
    for m in [open_error(&p), m] {
        assert!(!m.contains(s.0.to_str().unwrap()), "{m}");
    }
}

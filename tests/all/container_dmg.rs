//! Apple image containers (DMG, sparse image, sparse bundle) through
//! `FileSource`, judged by bytes the images were made from:
//!
//! - `fixtures/container-dmg-mac`: made by `hdiutil` of a real macOS
//!   (fixtures/container-dmg/gen.sh): whole-disk hashes recorded by the Mac
//!   (`dd` of the attached device, and `hdiutil convert -format UDTO`) and
//!   a SHA-256 of every file of the volume.
//! - `fixtures/container-dmg-local`, `-small`: the same raw HFS+ disk wrapped
//!   by tools/make_dmg_local.py in every layout this program reads; the
//!   disk each must read as is in DISKS.sha256.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use rawfscore::disk::gpt::scan_partitions;
use rawfscore::disk::probe::probe_fs_at;
use rawfscore::disk::{DiskSource, FileSource};
use rawfscore::fs_core::FileSystem;
use rawfscore::fs_engine::{self, Engine};

use crate::apfs_common::sha256;
use crate::data::Rng;

fn fixtures() -> PathBuf {
    crate::tools::root("fixtures")
}

/// A fixture family folder, or None (noted, or a failure when fixtures are
/// required).
fn family(name: &str) -> Option<PathBuf> {
    let p = fixtures().join(name);
    if p.is_dir() {
        Some(p)
    } else {
        eprintln!("skipped: fixtures/{name} missing (fixtures/container-dmg/gen.sh)");
        crate::strict::missing(name);
        None
    }
}

fn sums(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once("  "))
        .map(|(h, n)| (n.to_string(), h.to_string()))
        .collect()
}

/// A scratch copy (a file or a folder) deleted on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn of(src: &Path, name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("rawfs-cdmg-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dst = dir.join(src.file_name().unwrap());
        copy_all(src, &dst);
        Scratch(dst)
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn copy_all(src: &Path, dst: &Path) {
    if src.is_dir() {
        std::fs::create_dir_all(dst).unwrap();
        for e in std::fs::read_dir(src).unwrap().flatten() {
            copy_all(&e.path(), &dst.join(e.file_name()));
        }
    } else {
        crate::sparse::copy(src, dst).unwrap();
    }
}

/// SHA-256 of the whole disk as `FileSource` reads it.
fn disk_sha(path: &str) -> String {
    use sha2::Digest;
    let src = FileSource::open(path).unwrap_or_else(|e| panic!("{e}"));
    let size = src.size().unwrap();
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0u64;
    while at < size {
        let n = src.read_at(at, &mut buf).unwrap();
        assert!(n > 0, "short read at {at}");
        h.update(&buf[..n]);
        at += n as u64;
    }
    h.finalize().iter().map(|x| format!("{x:02x}")).collect()
}

/// The volumes of a disk: (offset, size, kind) of every partition with a
/// filesystem, or the disk itself.
fn volumes(path: &str) -> Vec<(u64, u64, String)> {
    let src = FileSource::open(path).unwrap();
    let mut out = Vec::new();
    for p in scan_partitions(&src) {
        if let Some(k) = p.fs_guess.filter(|k| fs_engine::handles(k)) {
            out.push((p.start_offset, p.size_bytes, k));
        }
    }
    if let Some(k) = probe_fs_at(&src, 0).filter(|k| out.is_empty() && fs_engine::handles(k)) {
        out.push((0, src.size().unwrap(), k));
    }
    out
}

fn engine(path: &str, vol: &(u64, u64, String), write: bool) -> Box<dyn Engine> {
    let src = if write {
        FileSource::open_rw(path)
    } else {
        FileSource::open(path)
    }
    .unwrap();
    fs_engine::open(&vol.2, Box::new(src), vol.0, write)
        .expect("a kind of the registry")
        .unwrap_or_else(|e| panic!("{} volume: {e}", vol.2))
}

fn walk(fs: &dyn FileSystem, dir: &str, out: &mut BTreeMap<String, String>) {
    for e in fs.list(dir).unwrap() {
        if e.name.starts_with('.') || e.name.starts_with('\0') {
            continue;
        }
        let p = format!("{}/{}", dir.trim_end_matches('/'), e.name);
        if e.is_dir {
            walk(fs, &p, out);
        } else if !e.is_symlink {
            out.insert(p.clone(), sha256(&fs.read_file_all(&p, 1 << 30).unwrap()));
        }
    }
}

/// Every regular file of the volume: path to SHA-256.
fn tree(fs: &dyn FileSystem) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    walk(fs, "/", &mut out);
    out
}

/// A volume slice of the disk written to a file, for the checkers.
fn extract(path: &str, vol: &(u64, u64, String), to: &Path) {
    use std::io::Write;
    let src = FileSource::open(path).unwrap();
    let mut f = std::fs::File::create(to).unwrap();
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0u64;
    while at < vol.1 {
        let want = ((vol.1 - at) as usize).min(buf.len());
        let n = src.read_at(vol.0 + at, &mut buf[..want]).unwrap();
        assert!(n > 0);
        f.write_all(&buf[..n]).unwrap();
        at += n as u64;
    }
}

/// `fsck.hfsplus -f -n` of the HFS+ volume inside the image; false when the
/// tool is missing (a failure when RAWFS_REQUIRE_TOOLS is set).
fn fsck_hfsplus(path: &str, vol: &(u64, u64, String), when: &str) -> bool {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let tmp = std::env::temp_dir().join(format!(
        "rawfs-cdmg-fsck-{}-{}.img",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    extract(path, vol, &tmp);
    let r = Command::new("fsck.hfsplus")
        .args(["-f", "-n"])
        .arg(&tmp)
        .output();
    let _ = std::fs::remove_file(&tmp);
    match r {
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stdout).into_owned()
                + &String::from_utf8_lossy(&o.stderr);
            assert!(
                o.status.success() && text.contains("appears to be OK"),
                "fsck {when}:\n{text}"
            );
            true
        }
        Err(_) => {
            assert!(
                !crate::strict::required("RAWFS_REQUIRE_TOOLS"),
                "fsck.hfsplus missing"
            );
            eprintln!("skipping fsck: fsck.hfsplus not installed");
            false
        }
    }
}

fn images(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy().into_owned();
            !n.starts_with('.') && !n.ends_with(".sha256") && !n.ends_with(".txt")
        })
        .collect();
    v.sort();
    v
}

fn name_of(p: &Path) -> String {
    p.file_name().unwrap().to_string_lossy().into_owned()
}

fn format_of(path: &str) -> Option<String> {
    FileSource::open(path).unwrap().container_format()
}

// ---- made by a real macOS ---------------------------------------------

fn mac_images() -> Option<(PathBuf, Vec<PathBuf>)> {
    let root = family("container-dmg-mac")?;
    let imgs = images(&root.join("images"));
    Some((root, imgs))
}

fn stem(p: &Path) -> String {
    name_of(p).split('.').next().unwrap().to_string()
}

#[test]
fn mac_images_read_as_the_disk_the_mac_saw() {
    let Some((root, imgs)) = mac_images() else {
        return;
    };
    let mut checked = 0;
    for img in &imgs {
        let n = stem(img);
        let disk = sums_one(&root.join(format!("{n}.disk.sha256")));
        let Some(disk) = disk else {
            continue;
        };
        let udto = sums_one(&root.join(format!("{n}.udto.sha256")));
        let got = disk_sha(img.to_str().unwrap());
        assert_eq!(got, disk, "{}: whole disk (dd of the attached device)", name_of(img));
        assert_eq!(Some(got), udto, "{}: hdiutil convert -format UDTO", name_of(img));
        checked += 1;
    }
    assert!(checked >= 10, "only {checked} images checked");
}

/// A listing as volume paths (`./a/b` is `/a/b`), names composed.
fn relative(listing: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    listing
        .iter()
        .map(|(k, v)| (k.trim_start_matches('.').replace("e\u{301}", "\u{e9}"), v.clone()))
        .collect()
}

/// The first word of a one line hash file.
fn sums_one(p: &Path) -> Option<String> {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|t| t.split_whitespace().next().map(str::to_string))
}

#[test]
fn mac_image_formats_are_named() {
    let Some((_, imgs)) = mac_images() else {
        return;
    };
    for img in &imgs {
        let n = stem(img);
        let want = match n.split('-').next().unwrap() {
            "udzo" | "udzo9" => Some("DMG (UDZO, zlib)"),
            "udbz" => Some("DMG (UDBZ, bzip2)"),
            "ulfo" => Some("DMG (ULFO, LZFSE)"),
            "sparse" => Some("Sparse image"),
            "udrw" | "udto" => None,
            _ => continue,
        };
        let got = format_of(img.to_str().unwrap());
        if n.starts_with("sb") {
            assert!(got.unwrap().starts_with("Sparse bundle (v"), "{n}");
        } else {
            assert_eq!(got.as_deref(), want, "{n}");
        }
    }
}

#[test]
fn mac_volumes_hold_the_files_the_mac_listed() {
    let Some((root, imgs)) = mac_images() else {
        return;
    };
    let source = sums(&root.join("SOURCE.sha256"));
    assert!(source.len() > 100);
    let mut mounted = 0;
    for img in &imgs {
        let n = stem(img);
        let listed = sums(&root.join(format!("{n}.files.sha256")));
        if listed.is_empty() {
            continue;
        }
        let path = img.to_str().unwrap();
        let vols = volumes(path);
        assert!(!vols.is_empty(), "{n}: no volume found in the disk");
        let want = relative(&listed);
        assert!(
            want == relative(&source),
            "{n}: the Mac's listing is not the source tree"
        );
        let fs = engine(path, &vols[0], false);
        let mut got = tree(fs.as_ref());
        // An APFS container shows its volume as a folder.
        if got.keys().all(|k| k.split('/').nth(1) != Some("sizes")) {
            let prefix = got.keys().next().and_then(|k| k.split('/').nth(1)).map(str::to_string);
            if let Some(p) = prefix {
                got = got
                    .into_iter()
                    .map(|(k, v)| (k.replacen(&format!("/{p}"), "", 1), v))
                    .collect();
            }
        }
        let got: BTreeMap<String, String> = got
            .into_iter()
            .map(|(k, v)| (k.replace("e\u{301}", "\u{e9}"), v))
            .collect();
        let diff: Vec<&String> = got
            .keys()
            .chain(want.keys())
            .filter(|k| got.get(*k) != want.get(*k))
            .take(5)
            .collect();
        assert!(diff.is_empty(), "{n}: files of the {} volume differ: {diff:?}", vols[0].2);
        mounted += 1;
    }
    assert!(mounted >= 10, "only {mounted} volumes compared");
}

#[test]
fn mac_images_that_cannot_be_read_say_why() {
    let Some((_, imgs)) = mac_images() else {
        return;
    };
    for img in &imgs {
        let n = stem(img);
        let e = match FileSource::open(img.to_str().unwrap()) {
            Err(e) => e.to_string(),
            Ok(_) => continue,
        };
        match n.as_str() {
            "enc" => assert!(e.contains("DMG encryption"), "{e}"),
            "ulmo" => assert!(e.contains("LZMA"), "{e}"),
            _ => panic!("{n}: {e}"),
        }
    }
    assert!(imgs.iter().any(|p| stem(p) == "enc"), "no encrypted image");
}

// ---- wrapped by tools/make_dmg_local.py ---------------------------------

#[test]
fn local_images_read_as_the_disk_they_wrap() {
    let Some(dir) = family("container-dmg-local") else {
        return;
    };
    let want = sums(&dir.join("DISKS.sha256"));
    assert!(want.len() >= 12);
    for (name, hash) in &want {
        assert_eq!(&disk_sha(dir.join(name).to_str().unwrap()), hash, "{name}");
    }
}

#[test]
fn local_images_mount_like_the_raw_disk() {
    let Some(dir) = family("container-dmg-local") else {
        return;
    };
    let raw = fixtures().join("hfsplus-decmpfs.img");
    if !raw.exists() {
        crate::strict::missing("hfsplus-decmpfs.img");
        return;
    }
    let vols = volumes(raw.to_str().unwrap());
    let reference = tree(engine(raw.to_str().unwrap(), &vols[0], false).as_ref());
    assert!(reference.len() > 3, "{reference:?}");
    for name in sums(&dir.join("DISKS.sha256")).keys().filter(|n| *n != "many.sparseimage") {
        let path = dir.join(name);
        let v = volumes(path.to_str().unwrap());
        assert_eq!(v.len(), 1, "{name}");
        let got = tree(engine(path.to_str().unwrap(), &v[0], false).as_ref());
        assert_eq!(got, reference, "{name}");
    }
}

#[test]
fn a_sparse_image_with_a_long_band_table_mounts() {
    let Some(dir) = family("container-dmg-local") else {
        return;
    };
    let raw = fixtures().join("hfsplus-linux-j.img");
    if !raw.exists() {
        crate::strict::missing("hfsplus-linux-j.img");
        return;
    }
    let path = dir.join("many.sparseimage");
    let want = tree(engine(raw.to_str().unwrap(), &volumes(raw.to_str().unwrap())[0], false).as_ref());
    let got = tree(engine(path.to_str().unwrap(), &volumes(path.to_str().unwrap())[0], false).as_ref());
    assert!(want.len() > 100);
    assert_eq!(got, want);
    // The header is longer than 4096 bytes here; writes keep it working.
    write_and_judge(&path, "many", 0);
}

#[test]
fn local_formats_are_named() {
    let Some(dir) = family("container-dmg-local") else {
        return;
    };
    for (name, want) in [
        ("udzo.dmg", "DMG (UDZO, zlib)"),
        ("udzo-rsrc.dmg", "DMG (UDZO, zlib)"),
        ("udbz.dmg", "DMG (UDBZ, bzip2)"),
        ("ulfo.dmg", "DMG (ULFO, LZFSE)"),
        ("udco.dmg", "DMG (UDCO, ADC)"),
        ("udrw.dmg", "DMG (UDRW)"),
        ("plain.sparseimage", "Sparse image"),
        ("gpt.sparsebundle", "Sparse bundle (v2)"),
        ("small.sparsebundle", "Sparse bundle (v1)"),
    ] {
        assert_eq!(
            format_of(dir.join(name).to_str().unwrap()).as_deref(),
            Some(want),
            "{name}"
        );
    }
    // A bundle opens through its Info.plist as well.
    let by_plist = dir.join("gpt.sparsebundle/Info.plist");
    assert_eq!(
        format_of(by_plist.to_str().unwrap()).as_deref(),
        Some("Sparse bundle (v2)")
    );
}

#[test]
fn compressed_images_are_read_only_by_design() {
    let Some(dir) = family("container-dmg-local") else {
        return;
    };
    for name in ["udzo.dmg", "udbz.dmg", "ulfo.dmg", "udco.dmg"] {
        let s = Scratch::of(&dir.join(name), "ro");
        let src = FileSource::open_rw(s.path()).unwrap();
        let e = src.write_at(0, b"x").unwrap_err();
        assert!(
            e.to_string()
                .contains("compressed images (UDZO/UDBZ/ULFO) are read-only; convert to UDRW first"),
            "{name}: {e}"
        );
        drop(src);
        assert_eq!(
            std::fs::read(&s.0).unwrap(),
            std::fs::read(dir.join(name)).unwrap(),
            "{name} changed"
        );
    }
}

// ---- writes -----------------------------------------------------------

fn put(fs: &mut dyn Engine, path: &str, data: &[u8]) {
    fs.write_from(path, data.len() as u64, &mut &data[..])
        .unwrap_or_else(|e| panic!("write {path}: {e}"));
}

fn pattern(n: usize, seed: u32) -> Vec<u8> {
    crate::data::xorshift(n, seed)
}

/// Writes files through the engine into a copy of `src`, then judges the
/// result: `fsck.hfsplus` on the volume, a re-read of every file, and the
/// untouched files still the same.
fn write_and_judge(src: &Path, name: &str, files: usize) -> (Scratch, BTreeMap<String, String>) {
    let s = Scratch::of(src, name);
    let vols = volumes(s.path());
    assert_eq!(vols.len(), 1, "{name}");
    let before = tree(engine(s.path(), &vols[0], false).as_ref());
    let big = pattern(if files > 0 { 3 << 20 } else { 100_000 }, 5);
    {
        let mut fs = engine(s.path(), &vols[0], true);
        assert!(
            fs.writable(),
            "{name}: {:?}",
            fs.write_blockers().iter().map(|b| b.error().to_string()).collect::<Vec<_>>()
        );
        fs.make_dir("/written").unwrap();
        put(fs.as_mut(), "/written/small", b"hello container");
        put(fs.as_mut(), "/written/big", &big);
        for i in 0..files {
            put(fs.as_mut(), &format!("/written/f{i}"), &pattern(i * 1000, i as u32));
        }
    }
    if vols[0].2 == "hfsplus" {
        fsck_hfsplus(s.path(), &vols[0], &format!("{name} after writes"));
    }
    let fs = engine(s.path(), &vols[0], false);
    assert_eq!(fs.read_file_all("/written/small", 1 << 20).unwrap(), b"hello container");
    assert_eq!(fs.read_file_all("/written/big", 1 << 24).unwrap(), big);
    for i in 0..files {
        assert_eq!(
            fs.read_file_all(&format!("/written/f{i}"), 1 << 20).unwrap(),
            pattern(i * 1000, i as u32),
            "{name} f{i}"
        );
    }
    let after = tree(fs.as_ref());
    for (k, v) in &before {
        assert_eq!(after.get(k), Some(v), "{name}: {k} changed");
    }
    (s, after)
}

#[test]
fn local_writes_on_raw_dmg_sparse_bundle_and_sparse_image() {
    let Some(dir) = family("container-dmg-local") else {
        return;
    };
    for name in [
        "udrw.dmg",
        "udrw-crc.dmg",
        "udrw-gpt.dmg",
        "gpt.sparsebundle",
        "small.sparsebundle",
        "plain.sparseimage",
        "gpt.sparseimage",
    ] {
        let (s, _) = write_and_judge(&dir.join(name), name, 40);
        if name == "udrw-crc.dmg" {
            // The checksums of the image say "none" after a write.
            let d = std::fs::read(&s.0).unwrap();
            let k = &d[d.len() - 512..];
            assert_eq!(&k[..4], b"koly");
            assert!(k[80..216].iter().all(|&b| b == 0), "data fork checksum");
            assert!(k[352..488].iter().all(|&b| b == 0), "master checksum");
        }
    }
}

/// Writes at places across bands and chunks straight into the container and
/// reads them back (what an unjournaled volume that the engine will not
/// write needs), then puts the old bytes back.
fn raw_writes_round_trip(path: &str) {
    let size = FileSource::open(path).unwrap().size().unwrap();
    let src = FileSource::open_rw(path).unwrap();
    let before = disk_sha(path);
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let mut saved = Vec::new();
    for i in 0..24u64 {
        let len = 1 + (rng.next() % 300_000).min(size / 4) as usize;
        let at = rng.next() % (size - len as u64);
        let mut old = vec![0u8; len];
        assert_eq!(src.read_at(at, &mut old).unwrap(), len);
        let data = pattern(len, i as u32 + 77);
        src.write_at(at, &data).unwrap();
        let mut back = vec![0u8; len];
        assert_eq!(src.read_at(at, &mut back).unwrap(), len);
        assert!(back == data, "{path}: read back at {at}");
        saved.push((at, old));
    }
    src.flush().unwrap();
    for (at, old) in saved.iter().rev() {
        src.write_at(*at, old).unwrap();
    }
    src.flush().unwrap();
    drop(src);
    assert_eq!(disk_sha(path), before, "{path}: the old bytes are back");
}

#[test]
fn mac_made_containers_take_writes() {
    let Some((_, imgs)) = mac_images() else {
        return;
    };
    let out = std::env::var_os("RAWFS_JUDGE_OUT").map(PathBuf::from);
    for img in &imgs {
        let n = stem(img);
        let ext = img.extension().map(|e| e.to_string_lossy().into_owned());
        let mut parts = n.split('-');
        let (Some(first), Some(kind)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !["sb", "sbsmall", "sparse", "udrw"].contains(&first) || first == "udrw" && kind == "multi" {
            continue;
        }
        if kind != "apfs" {
            // Made without a journal: the engine keeps HFS+ read-only.
            let s = Scratch::of(img, &format!("mac-raw-{n}"));
            raw_writes_round_trip(s.path());
            continue;
        }
        let (s, files) = write_and_judge(img, &format!("mac-{n}"), 40);
        if let Some(out) = &out {
            // For `hdiutil verify` and fsck_apfs on a Mac.
            std::fs::create_dir_all(out).unwrap();
            let name = format!("{n}.{}", ext.unwrap_or_default());
            copy_all(&s.0, &out.join(&name));
            let list: String = files.iter().map(|(p, h)| format!("{h}  .{p}\n")).collect();
            std::fs::write(out.join(format!("{n}.files.sha256")), list).unwrap();
        }
    }
}

// ---- power cuts ---------------------------------------------------------

#[test]
fn power_cuts_keep_sparse_bundle_sparse_image_and_raw_dmg_whole() {
    let Some(dir) = family("container-dmg-small") else {
        return;
    };
    for name in ["gpt.sparsebundle", "gpt.sparseimage", "udrw-gpt.dmg", "udrw-crc.dmg"] {
        let master = dir.join(name);
        let s = Scratch::of(&master, "cut");
        let vols = volumes(s.path());
        let old_tree = tree(engine(s.path(), &vols[0], false).as_ref());
        let data = pattern(150_000, 9);
        let mut cuts = 0;
        crate::cut::until_done(name, 5000, |cut, when| {
            // Back to the original, then write with the power failing.
            let _ = std::fs::remove_dir_all(&s.0);
            let _ = std::fs::remove_file(&s.0);
            copy_all(&master, &s.0);
            let done = {
                let src = crate::cut::cut_source(&s.0, cut);
                match fs_engine::open(&vols[0].2, Box::new(src), vols[0].0, true) {
                    Some(Ok(mut fs)) => {
                        fs.make_dir("/cutdir").is_ok()
                            && fs
                                .write_from("/cutdir/data", data.len() as u64, &mut &data[..])
                                .is_ok()
                    }
                    _ => false,
                }
            };
            cuts += 1;
            // The container opens, the volume mounts (the engine replays
            // its journal), and holds the old or the new state.
            {
                let fs = engine(s.path(), &vols[0], false);
                judge(fs.as_ref(), &old_tree, &data, when);
            }
            {
                let _ = engine(s.path(), &vols[0], true);
            }
            fsck_hfsplus(s.path(), &vols[0], when);
            let fs = engine(s.path(), &vols[0], false);
            judge(fs.as_ref(), &old_tree, &data, when);
            done
        });
        assert!(cuts > 5, "{name}: only {cuts} cut points");
    }
}

fn judge(fs: &dyn FileSystem, old: &BTreeMap<String, String>, data: &[u8], when: &str) {
    let now = tree(fs);
    for (k, v) in old {
        assert_eq!(now.get(k), Some(v), "{when}: {k}");
    }
    if let Some(h) = now.get("/cutdir/data") {
        assert_eq!(h, &sha256(data), "{when}: the file is half written");
    }
}

// ---- hostile input --------------------------------------------------------

/// Opens and reads whatever there is, bounded; only a panic is a failure.
fn poke(path: &str) {
    if let Ok(src) = FileSource::open(path) {
        let size = src.size().unwrap_or(0).min(64 << 20);
        let mut buf = vec![0u8; 1 << 16];
        let mut at = 0u64;
        while at < size {
            match src.read_at(at, &mut buf) {
                Ok(n) if n > 0 => at += n as u64,
                _ => at += 1 << 16,
            }
        }
        let _ = src.read_at(u64::MAX / 2, &mut buf);
    }
}

#[test]
fn mutated_dmg_files_never_panic() {
    let Some(dir) = family("container-dmg-local") else {
        return;
    };
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for name in ["udzo.dmg", "udbz.dmg", "ulfo.dmg", "udco.dmg", "udzo-rsrc.dmg"] {
        let good = std::fs::read(dir.join(name)).unwrap();
        let s = Scratch::of(&dir.join(name), "mut");
        for round in 0..300 {
            let mut bad = good.clone();
            let n = bad.len();
            // The trailer, the table behind the data fork, or anywhere.
            let at = match round % 3 {
                0 => n - 512 + (rng.next() as usize % 512),
                1 => n - 512 - (rng.next() as usize % 4096).min(n - 512),
                _ => rng.next() as usize % n,
            };
            bad[at] ^= 1 << (rng.next() % 8);
            if round % 5 == 0 {
                let at2 = rng.next() as usize % n;
                bad[at2] = rng.next() as u8;
            }
            crate::sparse::write(&s.0, &bad).unwrap();
            poke(s.path());
        }
        // Stubs: a trailer with absurd numbers, a cut file, an empty file.
        for cut in [0usize, 100, 511, 512, good.len() / 2, good.len() - 1] {
            crate::sparse::write(&s.0, &good[..cut]).unwrap();
            poke(s.path());
        }
        let mut huge = good.clone();
        let n = huge.len();
        for off in [492usize, 216, 224, 24, 32] {
            let mut h = good.clone();
            h[n - 512 + off..n - 512 + off + 8].copy_from_slice(&u64::MAX.to_be_bytes());
            crate::sparse::write(&s.0, &h).unwrap();
            poke(s.path());
            h[n - 512 + off..n - 512 + off + 8].copy_from_slice(&(1u64 << 43).to_be_bytes());
            crate::sparse::write(&s.0, &h).unwrap();
            poke(s.path());
        }
        huge[n - 512 + 224..n - 512 + 232].copy_from_slice(&(1u64 << 40).to_be_bytes());
        crate::sparse::write(&s.0, &huge).unwrap();
        assert!(FileSource::open(s.path()).is_err());
    }
}

#[test]
fn mutated_block_tables_never_panic() {
    let Some(dir) = family("container-dmg-local") else {
        return;
    };
    // Inside the XML of a UDZO image: the base64 of the tables.
    let good = std::fs::read(dir.join("udzo.dmg")).unwrap();
    let n = good.len();
    let xml_off = u64::from_be_bytes(good[n - 512 + 216..n - 512 + 224].try_into().unwrap()) as usize;
    let s = Scratch::of(&dir.join("udzo.dmg"), "tab");
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for _ in 0..400 {
        let mut bad = good.clone();
        let at = xml_off + rng.next() as usize % (n - 512 - xml_off);
        bad[at] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/<>=&"
            [rng.next() as usize % 68];
        std::fs::write(&s.0, &bad).unwrap();
        poke(s.path());
    }
}

#[test]
fn mutated_sparse_bundles_and_images_never_panic() {
    let Some(dir) = family("container-dmg-local") else {
        return;
    };
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    let b = Scratch::of(&dir.join("gpt.sparsebundle"), "mb");
    let info = std::fs::read(b.0.join("Info.plist")).unwrap();
    for _ in 0..300 {
        let mut bad = info.clone();
        let at = rng.next() as usize % bad.len();
        bad[at] = (rng.next() % 128) as u8;
        std::fs::write(b.0.join("Info.plist"), &bad).unwrap();
        poke(b.path());
    }
    for text in [
        "<plist><dict><key>diskimage-bundle-type</key><string>com.apple.diskimage.sparsebundle</string><key>band-size</key><integer>8388608</integer><key>size</key><integer>9223372036854775807</integer></dict></plist>",
        "<plist><dict><key>diskimage-bundle-type</key><string>com.apple.diskimage.sparsebundle</string><key>band-size</key><integer>512</integer><key>size</key><integer>1125899906842624</integer></dict></plist>",
        "<plist><dict><key>diskimage-bundle-type</key><string>com.apple.diskimage.sparsebundle</string><key>band-size</key><integer>-5</integer><key>size</key><integer>4096</integer></dict></plist>",
    ] {
        std::fs::write(b.0.join("Info.plist"), text).unwrap();
        poke(b.path());
    }
    let i = Scratch::of(&dir.join("gpt.sparseimage"), "mi");
    let good = std::fs::read(&i.0).unwrap();
    for round in 0..400 {
        let mut bad = good.clone();
        let at = if round % 2 == 0 {
            rng.next() as usize % 4096
        } else {
            rng.next() as usize % bad.len()
        };
        bad[at] = rng.next() as u8;
        std::fs::write(&i.0, &bad).unwrap();
        poke(i.path());
    }
    for off in [8usize, 16] {
        let mut bad = good.clone();
        bad[off..off + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        std::fs::write(&i.0, &bad).unwrap();
        poke(i.path());
    }
}

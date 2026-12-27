//! Build script.
//!
//! Deflates the language files (`lang/*.toml`) into `OUT_DIR/lang/<tag>.z`, which the program
//! embeds instead of the text (on every target, tests included).
//!
//! On Windows it also embeds the resources of the executable — the icon, the version
//! information (1.0.0.0) and the application manifest — compiled from `app.rc` by the
//! `embed-resource` crate: `rc.exe` (Visual Studio or the Windows SDK) on MSVC, `windres` on GNU.
//!
//! The manifest (`app.manifest`) says `asInvoker`: the window opens without elevation, and only
//! the reader's helper asks for administrator rights, when the user wants that. The manifest is
//! required because it carries the per-monitor DPI awareness (PerMonitorV2) and the long path
//! support; a machine without a resource compiler therefore stops the build with an error
//! instead of producing an executable without a manifest. `RAWFS_SKIP_RESOURCES=1` skips the
//! resources (an executable without icon and manifest, for checks only). On every other target
//! the resources are not built.

/// Writes `OUT_DIR/lang/<tag>.z` for each `lang/<tag>.toml`.
fn compress_languages() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo"))
        .join("lang");
    std::fs::create_dir_all(&out).expect("could not create OUT_DIR/lang");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=lang");
    let mut files: Vec<_> = std::fs::read_dir("lang")
        .expect("could not read lang/")
        .map(|e| e.expect("could not read lang/").path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .collect();
    files.sort();
    // The program is built around the English text: say so here, not in the
    // include that would fail later.
    let english = std::path::Path::new("lang/en-US.toml");
    assert!(
        std::fs::metadata(english).is_ok_and(|m| m.len() > 0),
        "lang/en-US.toml is missing or empty"
    );
    for p in files {
        let text = std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        let z = miniz_oxide::deflate::compress_to_vec_zlib(&text, 10);
        let tag = p.file_stem().expect("a file name").to_string_lossy().into_owned();
        std::fs::write(out.join(format!("{tag}.z")), z).unwrap_or_else(|e| panic!("{tag}.z: {e}"));
    }
}

fn main() {
    compress_languages();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    for f in ["build.rs", "app.rc", "app.manifest", "resources/icon.ico"] {
        println!("cargo:rerun-if-changed={f}");
    }
    println!("cargo:rerun-if-env-changed=RAWFS_SKIP_RESOURCES");
    if std::env::var_os("RAWFS_SKIP_RESOURCES").is_some() {
        println!("cargo:warning=RAWFS_SKIP_RESOURCES set: no icon, version or manifest");
        return;
    }
    embed_resource::compile("app.rc", embed_resource::NONE)
        .manifest_required()
        .expect("could not embed the Windows resources (app.rc)");
}

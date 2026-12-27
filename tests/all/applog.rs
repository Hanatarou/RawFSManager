//! The log: one file per run beside the program, old ones pruned, a link
//! refused, and nothing private in the lines.

use rawfscore::applog;
use rawfscore::fs_core::FsError;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn scratch(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("rawfsmanager-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

#[test]
fn scrub_hides_paths_and_names() {
    let s = applog::scrub(
        "failed on C:\\Users\\Ana\\secret.txt and /home/ana/cv.pdf with 'My Names' and \"x y\"",
    );
    assert!(
        !s.contains("Ana") && !s.contains("secret") && !s.contains("cv.pdf"),
        "{s}"
    );
    assert!(!s.contains("My Names") && !s.contains("x y"), "{s}");
    assert!(s.contains("<path>") && s.contains("<name>"), "{s}");
    // Line breaks and control characters cannot start a line of their own.
    let t = applog::scrub("one\r\ntwo\x07three");
    assert!(
        !t.contains('\n') && !t.contains('\r') && !t.contains('\x07'),
        "{t:?}"
    );
    // Long text is cut.
    assert!(applog::scrub(&"a ".repeat(2000)).chars().count() < 700);
    // Plain diagnostics stay readable.
    assert_eq!(
        applog::scrub("ext4 read-only, 3 files, 12 ms"),
        "ext4 read-only, 3 files, 12 ms"
    );
}

#[test]
fn errors_are_described_without_names() {
    let d = applog::describe_fs(&FsError::NotFound("/home/ana/diary.txt".into()));
    assert_eq!(d, "not found");
    let d = applog::describe_fs(&FsError::NotADirectory("/home/ana/diary.txt".into()));
    assert!(!d.contains("diary"), "{d}");
    let io = std::io::Error::from_raw_os_error(5);
    let d = applog::describe_fs(&FsError::Io(io));
    assert!(d.contains("OS error 5"), "{d}");
    let d = applog::describe_fs(&FsError::WriteRefused("'My Folder' already exists".into()));
    let line = applog::scrub(&d);
    assert!(!line.contains("My Folder"), "{line}");
}

#[test]
fn one_file_per_run_pruned_and_private() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("log");
    std::fs::create_dir_all(&dir).unwrap();
    // 40 old logs, a file that is not a log and a folder with a log name.
    for i in 0..40 {
        std::fs::write(
            dir.join(format!("RawFSManager_2020010{}_0000{:02}.log", i % 10, i)),
            b"old",
        )
        .unwrap();
    }
    std::fs::write(dir.join("notes.txt"), b"mine").unwrap();
    std::fs::create_dir(dir.join("RawFSManager_20200101_000000.log.d")).unwrap();

    applog::init_in(&dir);
    let file = applog::current_file().expect("a log file for this run");
    assert!(file.starts_with(&dir));
    let name = file.file_name().unwrap().to_string_lossy().to_string();
    assert!(
        name.starts_with("RawFSManager_") && name.ends_with(".log"),
        "{name}"
    );
    assert_eq!(
        name.len(),
        "RawFSManager_yyyyMMdd_HHmmss.log".len(),
        "{name}"
    );

    applog::info("volume opened: ext4, read-only");
    applog::io_error("open source", &std::io::Error::from_raw_os_error(5));
    applog::fs_error(
        "list a folder",
        &FsError::NotFound("/secret-folder/file.bin".into()),
    );
    applog::error("could not read C:\\Users\\Ana\\Documents\\taxes.xlsx");

    let bytes = std::fs::read(&file).unwrap();
    assert_eq!(&bytes[..3], &[0xEF, 0xBB, 0xBF], "byte order mark");
    let text = String::from_utf8_lossy(&bytes[3..]).to_string();
    for line in text
        .lines()
        .filter(|l| l.contains("volume opened") || l.contains("open source failed"))
    {
        // yyyy-MM-dd HH:mm:ss [LEVEL] message
        let b = line.as_bytes();
        assert!(
            b[4] == b'-' && b[7] == b'-' && b[10] == b' ' && b[13] == b':' && b[16] == b':',
            "{line}"
        );
        assert!(
            line[19..].starts_with(" [INFO ]") || line[19..].starts_with(" [ERROR]"),
            "{line}"
        );
    }
    assert!(text.contains("OS error 5"));
    assert!(text.contains("[ERROR]"));
    for secret in ["secret-folder", "file.bin", "Ana", "taxes", "Documents"] {
        assert!(!text.contains(secret), "the log holds {secret}: {text}");
    }

    let logs = |dir: &std::path::Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().unwrap().is_file())
            .filter(|e| e.file_name().to_string_lossy().starts_with("RawFSManager_"))
            .count()
    };
    assert_eq!(
        logs(&dir),
        applog::LOGS_KEPT,
        "the oldest are deleted, this run's stays"
    );
    assert!(
        dir.join("notes.txt").exists(),
        "other files are never touched"
    );
    assert!(dir.join("RawFSManager_20200101_000000.log.d").is_dir());
    applog::disable();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_link_in_place_of_the_log_folder_is_refused() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let real = scratch("real");
    let link = scratch("link");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join("RawFSManager_20200101_000000.log"), b"keep me").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    applog::init_in(&link);
    assert!(applog::current_file().is_none());
    assert!(applog::is_broken());
    applog::error("nothing may be written");
    assert_eq!(std::fs::read_dir(&real).unwrap().count(), 1);
    assert_eq!(
        std::fs::read(real.join("RawFSManager_20200101_000000.log")).unwrap(),
        b"keep me"
    );
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&real);
}

#[test]
fn hostile_text_leaves_no_path_name_or_identifier() {
    let cases = [
        "open \\\\server\\share\\Ana\\diary.docx failed",
        "device \\\\.\\PhysicalDrive3 hash 0123456789ABCDEF0123",
        "uuid 3f2504e0-4f89-11d3-9a0c-0305e82c3301 label 'Meu Disco'",
        "mail ana@example.com wrote \"relatório ção 日本語.pdf\"",
        "unix /home/ana/.ssh/id_rsa and ./relative/../x and C:/Users/Ana/a.txt",
        "tab\tand\u{0}nul\u{1b}[31mred",
    ];
    for c in cases {
        let s = applog::scrub(c);
        for secret in [
            "Ana", "diary", "server", "share", "0123456789", "3f2504e0", "Meu Disco",
            "example.com", "relatório", "日本語", "ssh", "id_rsa", "relative", "a.txt",
        ] {
            assert!(!s.contains(secret), "{secret} survives in {s:?} (from {c:?})");
        }
        assert!(!s.contains(['\t', '\u{0}', '\u{1b}']), "{s:?}");
    }
    // What a diagnosis needs survives.
    for keep in [
        "partition table: GPT, 2 partition(s): 1: ext4 20.0 GiB; 2: swap 1.0 GiB",
        "source: 465.8 GiB, disk Samsung SSD 860 EVO (SATA)",
        "operation #3 import files ended: 12 files, 4096 bytes, 0 error(s), cancelled false, 85 ms",
        "volume opened: ext3, read-write, 412 ms",
        "slow step: read the journal map took 1500 ms",
    ] {
        assert_eq!(applog::scrub(keep), keep);
    }
}

#[test]
fn operations_are_numbered_and_slow_steps_speak() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let a = applog::next_op();
    let b = applog::next_op();
    assert!(b > a);

    let dir = scratch("steps");
    std::fs::create_dir_all(&dir).unwrap();
    applog::init_in(&dir);
    let file = applog::current_file().unwrap();
    {
        let _fast = applog::step("a quick step");
    }
    {
        let _slow = applog::step("a slow step");
        std::thread::sleep(std::time::Duration::from_millis(1100));
    }
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    applog::disable();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!text.contains("quick"), "{text}");
    assert!(text.contains("slow step: a slow step took 1"), "{text}");
}

#[test]
fn a_runaway_loop_cannot_fill_the_disk() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = scratch("cap");
    std::fs::create_dir_all(&dir).unwrap();
    applog::init_in(&dir);
    let file = applog::current_file().unwrap();
    let line = "x".repeat(500);
    for _ in 0..40_000 {
        applog::info(&line);
    }
    applog::error("an error still goes through");
    let size = std::fs::metadata(&file).unwrap().len();
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    applog::disable();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(size < applog::MAX_BYTES + 4096, "{size} bytes");
    assert!(text.contains("log size limit reached"), "no notice");
    assert!(text.contains("an error still goes through"), "errors are kept");
}

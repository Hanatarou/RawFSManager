//! What the application needs of the host: safe names, new files that never
//! overwrite, and what kind of source a path is.

/// The last part of a path of this computer (the whole of it when it has one).
pub(super) fn leaf(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or(p)
}

/// What kind of source a path is (never the path itself), for the log.
pub(super) fn source_kind(path: &str) -> &'static str {
    let low = path.to_ascii_lowercase();
    if low.starts_with("\\\\.\\physicaldrive") {
        "physical disk"
    } else if low.starts_with("\\\\.\\") || low.starts_with("/dev/") {
        "device"
    } else {
        "image file"
    }
}

/// A Linux file name made safe for the host: no separators, no reserved
/// characters or device names, never "." or "..".
pub(super) fn host_name(name: &str) -> String {
    let mut n: String = name
        .chars()
        .map(|c| {
            if crate::winvfs_core::bad_char(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    while n.ends_with('.') || n.ends_with(' ') {
        n.pop();
    }
    if n.is_empty() {
        return "_".into();
    }
    if crate::winvfs_core::is_device_name(&n) {
        n.insert(0, '_');
    }
    if units(&n) > HOST_NAME_MAX {
        n = shortened(&n);
    }
    n
}

/// The longest name the host takes, in UTF-16 units.
const HOST_NAME_MAX: usize = 255;

/// An extension longer than this is cut like the rest of the name.
const HOST_EXT_MAX: usize = 32;

/// What ` (9999)` adds to a name.
const NUMBER_ROOM: usize = 7;

fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The start of `s` that fits in `max` UTF-16 units.
fn cut(s: &str, max: usize) -> &str {
    let mut used = 0;
    let end = s.char_indices().find(|(_, c)| {
        used += c.len_utf16();
        used > max
    });
    end.map_or(s, |(at, _)| &s[..at])
}

/// A name the host takes: the start of the long one, a mark made from all of
/// it (two names that only differ further on stay two, folders included) and
/// its extension.
fn shortened(name: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut h);
    let mark = format!("~{:08x}", h.finish() as u32);
    let (stem, ext) = host_split(name);
    let room = HOST_NAME_MAX - units(&mark) - units(ext);
    format!("{}{mark}{ext}", cut(stem, room))
}

/// [`split_name`] of a file, where an overlong extension counts as part of
/// the stem, so that it can be cut.
fn host_split(name: &str) -> (&str, &str) {
    let (stem, ext) = split_name(name, false);
    if units(ext) <= HOST_EXT_MAX { (stem, ext) } else { (name, "") }
}

/// The stem and extension to make `stem (n)ext` from, so that the result is
/// still a name the host takes.
pub(super) fn split_to_number(name: &str) -> (&str, &str) {
    let (stem, ext) = host_split(name);
    (cut(stem, HOST_NAME_MAX - units(ext) - NUMBER_ROOM), ext)
}

/// The stem and the extension (with its dot) of a name: the extension is what
/// follows the last dot (a leading dot is part of the name); folders have none.
pub(super) fn split_name(name: &str, is_dir: bool) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && !is_dir => name.split_at(i),
        _ => (name, ""),
    }
}

/// `name (n).ext`, the form of every name made to keep two entries apart.
pub(super) fn numbered(stem: &str, ext: &str, n: u32) -> String {
    format!("{stem} ({n}){ext}")
}

/// The last number tried to keep two entries apart, wherever that is done.
pub(super) const MAX_NAME_TRIES: u32 = 9999;

/// The first of `stem (2)ext`, `stem (3)ext`... that `taken` lets through;
/// none when every number up to the last one is taken.
pub(super) fn first_free<E>(
    stem: &str,
    ext: &str,
    mut taken: impl FnMut(&str) -> Result<bool, E>,
) -> Result<Option<String>, E> {
    for n in 2..=MAX_NAME_TRIES {
        let candidate = numbered(stem, ext, n);
        if !taken(&candidate)? {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

/// Gives a file or folder an extraction made the dates of its entry. A date
/// of creation or access the volume does not keep is the modification date;
/// with none at all the host keeps its own.
pub(super) fn set_dates(file: &std::fs::File, t: crate::fs_core::Times) -> std::io::Result<()> {
    use crate::filetime::system_time;
    let modified = t.modified.and_then(system_time);
    let mut times = std::fs::FileTimes::new();
    if let Some(m) = modified {
        times = times.set_modified(m);
    }
    if let Some(a) = t.accessed.and_then(system_time).or(modified) {
        times = times.set_accessed(a);
    }
    #[cfg(windows)]
    if let Some(c) = t.created.and_then(system_time).or(modified) {
        use std::os::windows::fs::FileTimesExt;
        times = times.set_created(c);
    }
    file.set_times(times)
}

/// A handle on a host folder that `set_dates` can write through.
pub(super) fn open_folder(path: &str) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES; FILE_FLAG_BACKUP_SEMANTICS opens a folder.
        options.access_mode(0x100).custom_flags(0x0200_0000);
    }
    #[cfg(not(windows))]
    options.read(true);
    options.open(path)
}

/// Creates a new host file; an existing one is never overwritten.
pub(super) fn create_unique(dest: &str) -> std::io::Result<(std::fs::File, std::path::PathBuf)> {
    let base = std::path::PathBuf::from(dest);
    let name = base.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let (stem, ext) = split_to_number(&name);
    let new = |path: &std::path::Path| std::fs::OpenOptions::new().write(true).create_new(true).open(path);
    let exists = |e: &std::io::Error| e.kind() == std::io::ErrorKind::AlreadyExists;
    match new(&base) {
        Ok(f) => return Ok((f, base)),
        Err(e) if exists(&e) => {}
        Err(e) => return Err(e),
    }
    let mut made = None;
    first_free(stem, ext, |candidate| {
        let path = base.with_file_name(candidate);
        match new(&path) {
            Ok(f) => {
                made = Some((f, path));
                Ok(false)
            }
            Err(e) if exists(&e) => Ok(true),
            Err(e) => Err(e),
        }
    })?;
    made.ok_or_else(|| std::io::Error::other(format!("no free name after {MAX_NAME_TRIES} tries")))
}

#[cfg(test)]
mod tests {
    use super::{host_name, units};

    #[test]
    fn a_long_name_is_cut_to_what_the_host_takes() {
        let long = "a".repeat(600);
        let one = host_name(&format!("{long}1.txt"));
        let two = host_name(&format!("{long}2.txt"));
        assert!(units(&one) <= 255 && one.ends_with(".txt"));
        assert_ne!(one, two);
        assert_eq!(host_name("short.txt"), "short.txt");
    }
}

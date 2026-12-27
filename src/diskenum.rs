//! diskenum — the disks offered in the drop list, enumerated without rights.
//!
//! Everything here opens disks with **zero access** (`dwDesiredAccess = 0`),
//! which any user is allowed to do: such a handle can only be used to query
//! attributes, never to read or write. Sizes come from
//! `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`. Opening a disk for reading or writing
//! stays in [`crate::disk::FileSource`], where Windows requires
//! Administrator — that step is explicit and guarded by the write-mode
//! checkbox in the UI.


/// One selectable disk in the drop list.
#[derive(Debug, Clone)]
pub struct DiskChoice {
    /// Short display name: `PhysicalDrive0`, `sda`, `nvme0n1`, ...
    pub name: String,
    /// Path handed to `FileSource::open` when the user picks this disk.
    pub path: String,
    /// Kind of medium reported by the OS, when available.
    pub media: MediaKind,
    /// Total size in bytes, when the OS reports it.
    pub size: Option<u64>,
    /// Make and model the disk reports (`Samsung SSD 970`), or empty.
    pub model: String,
    /// The Windows volumes on the disk (screen only, never written to the log).
    pub windows: Vec<WinVolume>,
}

/// A volume Windows has given a drive letter.
#[derive(Debug, Clone)]
pub struct WinVolume {
    pub letter: char,
    /// Volume label, possibly empty.
    pub label: String,
    /// Filesystem name Windows reports (`NTFS`, `FAT32`), possibly empty.
    pub fs: String,
    /// Partition number on the disk (0 when Windows does not say).
    pub partition: u32,
    /// Size of the partition in bytes (0 when unknown).
    pub size: u64,
}

/// Kind of medium.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    /// Non-removable (an internal disk).
    Fixed,
    /// Removable (USB enclosure, card reader, ...).
    Removable,
    /// The OS did not say.
    Unknown,
}

/// How many `PhysicalDrive<n>` numbers the Windows scan tries.
#[cfg(windows)]
const MAX_PHYSICAL_DRIVES: u32 = 256;

/// Lists the disks visible to the current user, sorted by path.
///
/// This never opens a disk for reading or writing, so it works without
/// Administrator rights even on Windows.
pub fn list_disks() -> Vec<DiskChoice> {
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        let letters = windows_letters();
        for n in 0..MAX_PHYSICAL_DRIVES {
            let path = format!("\\\\.\\PHYSICALDRIVE{n}");
            if let Some((media, size)) = probe_windows(&path) {
                out.push(DiskChoice {
                    name: format!("PhysicalDrive{n}"),
                    model: windows_model(&path),
                    windows: letters
                        .iter()
                        .filter(|(disk, _)| *disk == n)
                        .map(|(_, v)| v.clone())
                        .collect(),
                    path,
                    media,
                    size: Some(size),
                });
            }
        }
    }
    #[cfg(unix)]
    {
        if let Ok(rd) = std::fs::read_dir("/dev") {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let is_whole_disk = is_lettered_disk(&name) || is_nvme_namespace(&name) || is_mmc_disk(&name);
                if is_whole_disk {
                    out.push(DiskChoice {
                        name: name.clone(),
                        path: format!("/dev/{name}"),
                        media: MediaKind::Unknown,
                        size: None,
                        model: String::new(),
                        windows: Vec::new(),
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// MEDIA_TYPE values of IOCTL_DISK_GET_DRIVE_GEOMETRY (win32 MEDIA_TYPE
/// enum). Declared here with proper names: the generated crate exports them
/// as `FixedMedia`/`RemovableMedia`, which trips the non_upper_case_globals
/// warning when matched as patterns.
#[cfg(windows)]
const MEDIA_TYPE_REMOVABLE: i32 = 0x0000000B;
#[cfg(windows)]
const MEDIA_TYPE_FIXED: i32 = 0x0000000C;

/// Queries the geometry of one `\\.\PHYSICALDRIVE<n>` with a zero-access
/// handle; `None` when the disk is absent or the query fails.
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn probe_windows(path: &str) -> Option<(MediaKind, u64)> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::IOCTL_DISK_GET_DRIVE_GEOMETRY_EX;

    // A zero-access handle cannot read or write, so nothing can be damaged
    // here; it is allowed without Administrator.
    let handle = open_query(path)?;
    // SAFETY: DISK_GEOMETRY_EX is a plain C struct of integers; all-zero bytes are a valid value.
    let mut geo: windows_sys::Win32::System::Ioctl::DISK_GEOMETRY_EX =
        unsafe { std::mem::zeroed() };
    let mut returned: u32 = 0;
    // SAFETY: the output buffer `geo` outlives the call and its exact size
    // is passed; `returned` receives the number of bytes written.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            std::ptr::null(),
            0,
            (&mut geo as *mut windows_sys::Win32::System::Ioctl::DISK_GEOMETRY_EX)
                .cast::<core::ffi::c_void>(),
            size_of_val(&geo) as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    // SAFETY: `handle` came from CreateFileW above and is closed exactly once.
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return None;
    }
    let media = match geo.Geometry.MediaType {
        MEDIA_TYPE_FIXED => MediaKind::Fixed,
        MEDIA_TYPE_REMOVABLE => MediaKind::Removable,
        _ => MediaKind::Unknown,
    };
    Some((media, geo.DiskSize.max(0) as u64))
}

/// Opens `path` with a zero-access handle (nothing can be read or written
/// through it); `None` when it cannot be opened.
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn open_query(path: &str) -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let mut wide: Vec<u16> = path.encode_utf16().collect();
    wide.push(0);
    // SAFETY: `wide` is a NUL-terminated UTF-16 buffer that outlives the
    // call; zero access cannot read or write the device.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(handle)
}

/// Make and model of a disk (IOCTL_STORAGE_QUERY_PROPERTY, device
/// descriptor); empty when the disk does not say.
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn windows_model(path: &str) -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    let Some(handle) = open_query(path) else {
        return String::new();
    };
    let found = crate::disk::storage_descriptor(handle);
    // SAFETY: `handle` came from CreateFileW and is closed once.
    unsafe { CloseHandle(handle) };
    found.map(|(name, _)| name).unwrap_or_default()
}

/// The Windows volumes that have a drive letter: (physical disk number,
/// letter, volume label). A volume spread over several disks is listed for
/// each of them.
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn windows_letters() -> Vec<(u32, WinVolume)> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    let mut out = Vec::new();
    // SAFETY: plain query without arguments.
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root: Vec<u16> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
        // SAFETY: `root` is a NUL-terminated UTF-16 buffer.
        let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
        if kind != DRIVE_FIXED && kind != DRIVE_REMOVABLE {
            continue;
        }
        let Some(handle) = open_query(&format!("\\\\.\\{letter}:")) else {
            continue;
        };
        let extents = crate::volume_lock::handle_extents(handle, "drive letter")
            .map(|list| list.into_iter().map(|e| (e.disk, e.len)).collect::<Vec<_>>());
        let info = query_partition(handle);
        // SAFETY: `handle` came from CreateFileW and is closed once.
        unsafe { CloseHandle(handle) };
        let Some(extents) = extents else {
            continue;
        };
        let (partition, size) = info.unwrap_or((0, 0));
        let (label, fs) = query_label(&root);
        for (disk, extent) in extents {
            out.push((
                disk,
                WinVolume {
                    letter,
                    label: label.clone(),
                    fs: fs.clone(),
                    partition,
                    size: if size > 0 { size } else { extent },
                },
            ));
        }
    }
    out
}

/// The partition number and length of the volume open at `handle`.
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn query_partition(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<(u32, u64)> {
    use windows_sys::Win32::System::IO::DeviceIoControl;
    // PARTITION_INFORMATION_EX: PartitionLength (i64) at 16, PartitionNumber (u32) at 24.
    use windows_sys::Win32::System::Ioctl::IOCTL_DISK_GET_PARTITION_INFO_EX;
    let mut info = [0u8; 144];
    let mut got = 0u32;
    // SAFETY: the output buffer outlives the call and its size is passed.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_PARTITION_INFO_EX,
            std::ptr::null(),
            0,
            info.as_mut_ptr().cast(),
            info.len() as u32,
            &mut got,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || got < 28 {
        return None;
    }
    let len = i64::from_le_bytes(info[16..24].try_into().unwrap_or([0; 8]));
    let number = u32::from_le_bytes([info[24], info[25], info[26], info[27]]);
    Some((number, len.max(0) as u64))
}

/// The label and file system name of the volume with the root `root`
/// (NUL-terminated), both empty when Windows cannot say.
#[cfg(windows)]
#[allow(unsafe_code)] // windows-sys is raw FFI by design; each call is SAFETY-commented.
fn query_label(root: &[u16]) -> (String, String) {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let mut name = [0u16; 64];
    let mut fs_name = [0u16; 32];
    // SAFETY: `root`, `name` and `fs_name` outlive the call; the unused outputs are NULL.
    let got = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            name.as_mut_ptr(),
            name.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    let text = |buf: &[u16]| {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    };
    if got != 0 { (text(&name), text(&fs_name)) } else { (String::new(), String::new()) }
}

/// `sdX`, `hdX`, `vdX` or `xvdX` without a partition number.
#[cfg(unix)]
fn is_lettered_disk(name: &str) -> bool {
    ["sd", "hd", "vd", "xvd"].iter().any(|prefix| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| (1..=2).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_lowercase()))
    })
}

/// `mmcblk<n>` (the partitions are `mmcblk<n>p<m>`).
#[cfg(unix)]
fn is_mmc_disk(name: &str) -> bool {
    name.strip_prefix("mmcblk")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(unix)]
/// `nvme<controller>n<namespace>`: a whole NVMe disk, not a partition (`p<N>`) or the controller node.
fn is_nvme_namespace(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("nvme") else { return false };
    let Some((ctrl, ns)) = rest.split_once('n') else { return false };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(ctrl) && digits(ns)
}

#[cfg(all(test, unix))]
mod nvme_tests {
    use super::is_nvme_namespace;

    #[test]
    fn nvme_names() {
        assert!(is_nvme_namespace("nvme0n1"));
        assert!(is_nvme_namespace("nvme12n3"));
        assert!(!is_nvme_namespace("nvme0"));
        assert!(!is_nvme_namespace("nvme0n1p1"));
        assert!(!is_nvme_namespace("nvme0c0n1"));
    }
}

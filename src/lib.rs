//! Raw FS Manager — user-mode reader and writer for Linux filesystems.
//!
//! This crate is the engine: disk access, filesystem engines (ext2/3/4 and
//! btrfs, both read AND write), localization, settings and the application
//! state the GUI drives. It follows a single-crate layout:
//!
//! - [`disk`] — user-mode access to images and raw devices (`\\.\PHYSICALDRIVE`,
//!   `/dev/sdX`), GPT/MBR partition scanning, filesystem probing.
//! - [`diskenum`] — the disks offered in the drop list, enumerated with
//!   zero-access handles (no Administrator rights needed to list).
//! - [`fs_core`] — shared types: errors, entries, the `FileSystem` trait.
//! - [`fs_ext4`] — ext2/3/4 reader and writer (block/inode/directory layer).
//! - [`fs_btrfs`] — btrfs reader and writer (COW transaction engine).
//! - [`fs_engine`] — the common interface and registry of the other engines:
//!   [`fs_xfs`], [`fs_f2fs`], [`fs_hfsplus`], [`fs_ufs`], [`fs_apfs`], [`fs_zfs`].
//! - [`vdev_lvm`] — LVM2 volume groups as stacked virtual block devices
//!   (linear, striped, mirror, raid1, thin), over any `DiskSource`.
//! - [`lang`] — localization (TOML dictionaries in `lang/`).
//! - [`theme`] — the theme choice shared with the GUI.
//! - [`settings`] — portable INI settings file next to the executable.
//! - [`app`] — application state and actions (engine glue).
//!
//! The Windows GUI lives in the binary (`src/bin/`), painted directly with
//! GDI/GDI+ like a system program; it calls into this crate only.
//!
//! Code and comments are always in English; user-facing strings go through
//! the localization layer.

#![deny(unsafe_code)]
// The scoped exceptions are Windows FFI (windows-sys), each call SAFETY-commented:
// `diskenum` and `disk` (zero-access handles, geometry ioctls), `volume_lock`
// (volume locks), `winvfs` (Cloud Files), `imaging` (sparse files), `applog`,
// `elevate` and `filetime`.
// Before every module that uses its macro.
#[macro_use]
mod forward;
#[warn(missing_docs)]
pub mod app;
pub mod sync_util;
pub mod sysrand;
#[warn(missing_docs)]
pub mod lang;
#[warn(missing_docs)]
pub mod i18n_layout;
#[warn(missing_docs)]
pub mod i18n_text;
pub mod perm;
#[warn(missing_docs)]
pub mod settings;
#[warn(missing_docs)]
pub mod theme;

pub mod applog;
pub mod container;
pub mod undel_core;
pub mod winvfs_core;
pub mod winvfs_sync;
pub mod search;
pub mod broker;
pub mod handoff;
pub mod helper_proto;
#[cfg(windows)]
#[allow(unsafe_code)] // Cloud Files FFI (windows-sys), each call SAFETY-commented.
pub mod winvfs;
#[cfg(windows)]
pub mod winvfs_root;
mod quota_vfsv1;
pub mod ranges;
pub mod undel_nat;
pub mod undel_xf;
pub mod crypto;
mod crc32c;
pub(crate) mod dm_integrity;
pub mod disk;
#[cfg(test)]
pub(crate) mod test_disk;
pub mod diskenum;
pub mod elevate;
pub mod editing;
pub mod fs_acl;
pub mod fs_kauth;
pub mod fs_apfs;
pub mod fs_btrfs;
pub mod fs_core;
pub mod fs_crypt;
pub mod filetime;
pub mod fs_engine;
// Before the two engines that use its macro.
#[macro_use]
mod hfs_dispatch;
mod refusal;
pub mod fs_ext4;
pub mod fs_f2fs;
pub mod fs_romfs;
pub mod fs_reiserfs;
pub mod fs_reiser4;
pub mod fs_hfs;
pub mod fs_hfsplus;
pub mod fs_ufs;
pub mod fs_luks;
pub mod fs_xfs;
pub mod fs_zfs;
pub mod imaging;
pub mod volume_lock;
pub(crate) mod unicode_common;
pub(crate) mod vdev_intent;
pub mod vdev_lvm;
pub mod vdev_md;

pub use app::{App, LogKind};

/// Application identity used in window titles and the About page.
pub const APP_NAME: &str = "Raw FS Manager";

/// Current application version. The program is not released yet, so every
/// build is 1.0.1.0 (four numbers, like the version resource of the exe);
/// only the letter of the source zip advances between revisions.
pub const APP_VERSION: &str = "1.0.1.0";

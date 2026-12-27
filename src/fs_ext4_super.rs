//! ext2/3/4 superblock decoding and feature support policies.
//! Bit values follow e2fsprogs ext2_fs.h / kernel fs/ext4/ext4.h.

use crate::fs_core::{FsError, Result};

use crate::fs_core::uuid_text;
use crate::fs_ext4::util::{crc32c_raw, le16, le32, put32};

pub const MAGIC: u16 = 0xEF53;

// feature compat
pub const COMPAT_SPARSE_SUPER2: u32 = 0x200;
pub const COMPAT_ORPHAN_FILE: u32 = 0x1000;

// feature incompat
pub const INCOMPAT_FILETYPE: u32 = 0x0002;
pub const INCOMPAT_RECOVER: u32 = 0x0004;
pub const INCOMPAT_JOURNAL_DEV: u32 = 0x0008;
pub const INCOMPAT_META_BG: u32 = 0x0010;
pub const INCOMPAT_EXTENTS: u32 = 0x0040;
pub const INCOMPAT_64BIT: u32 = 0x0080;
pub const INCOMPAT_MMP: u32 = 0x0100;
pub const INCOMPAT_FLEX_BG: u32 = 0x0200;
pub const INCOMPAT_EA_INODE: u32 = 0x0400;
pub const INCOMPAT_DIRDATA: u32 = 0x1000;
pub const INCOMPAT_CSUM_SEED: u32 = 0x2000;
pub const INCOMPAT_LARGEDIR: u32 = 0x4000;
pub const INCOMPAT_INLINE_DATA: u32 = 0x8000;
pub const INCOMPAT_ENCRYPT: u32 = 0x10000;
pub const INCOMPAT_CASEFOLD: u32 = 0x20000;

// feature ro_compat
pub const RO_SPARSE_SUPER: u32 = 0x0001;
pub const RO_LARGE_FILE: u32 = 0x0002;
pub const RO_HUGE_FILE: u32 = 0x0008;
pub const RO_GDT_CSUM: u32 = 0x0010;
pub const RO_DIR_NLINK: u32 = 0x0020;
pub const RO_EXTRA_ISIZE: u32 = 0x0040;
pub const RO_HAS_SNAPSHOT: u32 = 0x0080;
pub const RO_QUOTA: u32 = 0x0100;
pub const RO_BIGALLOC: u32 = 0x0200;
pub const RO_METADATA_CSUM: u32 = 0x0400;
pub const RO_PROJECT: u32 = 0x2000;
pub const RO_VERITY: u32 = 0x8000;
/// ext4 readonly marker (set by `tune2fs -O readonly`): the volume is meant
/// to be mounted read-only; reading it is always safe.
pub const RO_READONLY: u32 = 0x1000;
/// Orphan file (e2fsprogs 1.47+ default with metadata_csum): deleted-but-open
/// inodes live in a dedicated file instead of the journal. On a cleanly
/// unmounted volume its entries are empty, so reading AND writing the rest of
/// the filesystem without touching it is what the kernel itself does.
pub const RO_ORPHAN_FILE: u32 = 0x1_0000;

// group flags (bg_flags)
pub const BG_INODE_UNINIT: u16 = 0x0001;
pub const BG_BLOCK_UNINIT: u16 = 0x0002;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureFlags {
    pub compat: u32,
    pub incompat: u32,
    pub ro_compat: u32,
}

#[derive(Debug, Clone)]
pub struct SuperBlock {
    /// Complete raw bytes (1024) — the base for the write patches.
    pub raw: Vec<u8>,
    pub inodes_count: u64,
    pub blocks_count: u64,
    pub free_blocks: u64,
    pub free_inodes: u64,
    pub first_data_block: u32,
    pub log_block_size: u32,
    pub blocks_per_group: u64,
    pub inodes_per_group: u64,
    pub inode_size: u16,
    pub rev_level: u32,
    pub state: u16,
    pub first_ino: u32,
    pub desc_size: u16,
    pub features: FeatureFlags,
    pub uuid: [u8; 16],
    pub label: String,
    pub journal_inum: u32,
    pub has_journal: bool,
    pub checksum_seed: u32,
    /// log2 of the blocks in an allocation cluster (0 without bigalloc).
    pub cluster_log: u32,
}

/// log2 of the blocks in an allocation cluster (0 without bigalloc). A
/// cluster smaller than a block, or of more than 2^16 blocks, is refused.
fn cluster_ratio_log(buf: &[u8], log_block_size: u32) -> Result<u32> {
    if le32(buf, 0x64) & RO_BIGALLOC == 0 {
        return Ok(0);
    }
    le32(buf, 0x1C)
        .checked_sub(log_block_size)
        .filter(|&log| log <= 16)
        .ok_or_else(|| FsError::Corrupt("bigalloc: bad cluster size".into()))
}

impl SuperBlock {
    /// `s_first_meta_bg`: the first descriptor block that meta_bg places.
    pub fn first_meta_bg(&self) -> u64 {
        u64::from(le32(&self.raw, 0x104))
    }

    /// `s_reserved_gdt_blocks`: room kept for the table to grow.
    pub fn reserved_gdt_blocks(&self) -> u64 {
        u64::from(le16(&self.raw, 0xCE))
    }

    pub fn parse(buf: &[u8]) -> Result<SuperBlock> {
        if buf.len() < 1024 {
            return Err(FsError::BadImage(
                "source too short to contain a superblock".into(),
            ));
        }
        let magic = le16(buf, 0x38);
        if magic != MAGIC {
            return Err(FsError::BadImage(format!(
                "ext2/3/4 magic (0xEF53) missing — found 0x{:04X}",
                magic
            )));
        }
        let log_block_size = le32(buf, 0x18);
        if log_block_size > 6 {
            return Err(FsError::Corrupt(format!(
                "invalid block size (log {})",
                log_block_size
            )));
        }
        let inode_size = le16(buf, 0x58);
        if !(128..=1024).contains(&inode_size) || !inode_size.is_multiple_of(4) {
            return Err(FsError::Corrupt(format!(
                "invalid inode size ({})",
                inode_size
            )));
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&buf[0x68..0x78]);
        let label_end = buf[0x78..0x88].iter().position(|&c| c == 0).unwrap_or(16);
        let label = String::from_utf8_lossy(&buf[0x78..0x78 + label_end]).into_owned();
        let compat = le32(buf, 0x5C);
        let incompat = le32(buf, 0x60);
        let ro_compat = le32(buf, 0x64);

        // Geometry every later division, shift and bitmap index relies on.
        // Checked here so that each reading of a superblock (the open, and
        // the one after the journal replay) goes through it.
        let block = 1024u64 << log_block_size;
        let blocks_count = le32(buf, 0x04) as u64 | ((le32(buf, 0x150) as u64) << 32);
        let first_data_block = le32(buf, 0x14);
        let blocks_per_group = u64::from(le32(buf, 0x20));
        let inodes_per_group = u64::from(le32(buf, 0x28));
        if blocks_per_group == 0 {
            return Err(FsError::Corrupt("blocks_per_group = 0".into()));
        }
        if inodes_per_group == 0 {
            return Err(FsError::Corrupt("inodes_per_group = 0".into()));
        }
        // one block of bitmap covers the clusters (blocks without bigalloc)
        // and the inodes of a group
        let ratio_log = cluster_ratio_log(buf, log_block_size)?;
        if (blocks_per_group >> ratio_log) > 8 * block || inodes_per_group > 8 * block {
            return Err(FsError::Corrupt(format!(
                "group of {blocks_per_group} blocks and {inodes_per_group} inodes does not fit its bitmaps"
            )));
        }
        if blocks_count <= u64::from(first_data_block) {
            return Err(FsError::Corrupt(format!(
                "block count {blocks_count} is below the first data block"
            )));
        }
        let desc_size = le16(buf, 0xFE);
        if le32(buf, 0x60) & INCOMPAT_64BIT != 0 && u64::from(desc_size) > block {
            return Err(FsError::Corrupt(format!(
                "group descriptors of {desc_size} bytes exceed the block"
            )));
        }
        // a size that does not divide the block has two readings of the table
        if le32(buf, 0x60) & INCOMPAT_64BIT != 0 && desc_size != 0 && !desc_size.is_power_of_two() {
            return Err(FsError::Corrupt(format!(
                "group descriptors of {desc_size} bytes do not divide the block"
            )));
        }

        Ok(SuperBlock {
            cluster_log: ratio_log,
            raw: buf[..1024].to_vec(),
            inodes_count: le32(buf, 0x00) as u64,
            blocks_count,
            free_blocks: le32(buf, 0x0C) as u64 | ((le32(buf, 0x158) as u64) << 32),
            free_inodes: le32(buf, 0x10) as u64,
            first_data_block,
            log_block_size,
            blocks_per_group,
            inodes_per_group,
            inode_size,
            rev_level: le32(buf, 0x4C),
            state: le16(buf, 0x3A),
            first_ino: le32(buf, 0x54),
            desc_size,
            features: FeatureFlags {
                compat,
                incompat,
                ro_compat,
            },
            uuid,
            label,
            journal_inum: le32(buf, 0xE0),
            has_journal: compat & 0x4 != 0,
            checksum_seed: le32(buf, 0x270),
        })
    }

    pub fn patch_free_blocks(&mut self, v: u64) {
        put32(&mut self.raw, 0x0C, v as u32);
        put32(&mut self.raw, 0x158, (v >> 32) as u32);
        self.free_blocks = v;
    }

    pub fn patch_free_inodes(&mut self, v: u64) {
        put32(&mut self.raw, 0x10, v as u32);
        self.free_inodes = v;
    }
}

const COMPAT_NAMES: &[(u32, &str)] = &[
    (0x4, "has_journal"),
    (0x10, "resize_inode"),
    (0x20, "dir_index"),
    (COMPAT_ORPHAN_FILE, "orphan_file"),
];
const INCOMPAT_NAMES: &[(u32, &str)] = &[
    (INCOMPAT_FILETYPE, "filetype"),
    (INCOMPAT_RECOVER, "needs_recovery"),
    (INCOMPAT_META_BG, "meta_bg"),
    (INCOMPAT_EXTENTS, "extents"),
    (INCOMPAT_64BIT, "64bit"),
    (INCOMPAT_MMP, "mmp"),
    (INCOMPAT_FLEX_BG, "flex_bg"),
    (INCOMPAT_EA_INODE, "ea_inode"),
    (INCOMPAT_DIRDATA, "dirdata"),
    (INCOMPAT_CSUM_SEED, "csum_seed"),
    (INCOMPAT_LARGEDIR, "large_dir"),
    (INCOMPAT_INLINE_DATA, "inline_data"),
    (INCOMPAT_ENCRYPT, "encrypt"),
    (INCOMPAT_CASEFOLD, "casefold"),
];
const RO_COMPAT_NAMES: &[(u32, &str)] = &[
    (RO_SPARSE_SUPER, "sparse_super"),
    (RO_LARGE_FILE, "large_file"),
    (RO_HUGE_FILE, "huge_file"),
    (RO_GDT_CSUM, "gdt_csum"),
    (RO_DIR_NLINK, "dir_nlink"),
    (RO_EXTRA_ISIZE, "extra_isize"),
    (RO_HAS_SNAPSHOT, "has_snapshot"),
    (RO_QUOTA, "quota"),
    (RO_BIGALLOC, "bigalloc"),
    (RO_METADATA_CSUM, "metadata_csum"),
    (RO_PROJECT, "project"),
    (RO_VERITY, "verity"),
    (RO_READONLY, "readonly"),
    (RO_ORPHAN_FILE, "orphan_file"),
];

/// Known feature bit names (for `info`), and the unknown `incompat` and
/// `ro_compat` bits.
pub fn describe_features(f: FeatureFlags) -> (Vec<String>, Vec<String>) {
    let mut names = Vec::new();
    let mut unknown = Vec::new();
    for (bits, table) in [(f.compat, COMPAT_NAMES), (f.incompat, INCOMPAT_NAMES), (f.ro_compat, RO_COMPAT_NAMES)] {
        names.extend(table.iter().filter(|(bit, _)| bits & bit != 0).map(|(_, name)| (*name).to_string()));
    }
    // The journal device bit is known but has no name to show.
    for (label, bits, table, unnamed) in [
        ("incompat", f.incompat, INCOMPAT_NAMES, INCOMPAT_JOURNAL_DEV),
        ("ro_compat", f.ro_compat, RO_COMPAT_NAMES, 0),
    ] {
        let rest = bits & !table.iter().fold(unnamed, |known, (bit, _)| known | bit);
        unknown.extend((0..32).map(|b| 1u32 << b).filter(|b| rest & b != 0).map(|b| format!("{label} 0x{b:X}")));
    }
    (names, unknown)
}

/// The unknown `ro_compat` bits among `unknown`, and why they refuse writing.
pub(crate) fn unknown_ro_compat<S: AsRef<str>>(unknown: &[S]) -> Option<(Vec<String>, String)> {
    let bits: Vec<String> = unknown
        .iter()
        .map(|u| u.as_ref())
        .filter(|u| u.starts_with("ro_compat"))
        .map(str::to_string)
        .collect();
    let why = format!("unknown ro_compat bits ({}) — open read-only instead", bits.join(", "));
    (!bits.is_empty()).then_some((bits, why))
}

/// Refusal/warning policy. Returns warnings or a support error.
///
/// Semantics follow ext4 itself: an unknown `incompat` bit means the on-disk
/// layout may be uninterpretable, so opening is refused. An unknown
/// `ro_compat` bit is by definition compatible with reading — the kernel
/// mounts such volumes read-only — so a read-only open is allowed with a
/// warning, and only a write open is refused (we cannot know how the
/// feature affects metadata we would modify).
pub fn check_support(f: FeatureFlags, allow_dirty: bool, writable: bool) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    let (_names, unknown) = describe_features(f);
    if !unknown.is_empty() {
        // Unknown incompat bits: refuse outright, the layout may be unreadable.
        let unk_inc: Vec<String> = unknown
            .iter()
            .filter(|u| u.starts_with("incompat"))
            .map(|u| u.to_string())
            .collect();
        if !unk_inc.is_empty() {
            return Err(FsError::Unsupported(format!(
                "unknown feature bits ({}) — refusing for safety",
                unk_inc.join(", ")
            )));
        }
        // Unknown ro_compat bits: safe to read (that is what ro_compat means);
        // refuse only when the caller wants to write.
        if let Some((_, refusal)) = unknown_ro_compat(&unknown).filter(|_| writable) {
            return Err(FsError::Unsupported(refusal));
        }
        warnings.push(format!(
            "unknown ro_compat bits ({}) present: opened read-only at your own risk",
            unknown.join(", ")
        ));
    }
    if f.incompat & INCOMPAT_RECOVER != 0 {
        if !allow_dirty {
            return Err(FsError::Dirty(
                "journal contains pending transactions; unmount cleanly (or run fsck) before use"
                    .into(),
            ));
        }
        warnings.push(
            "journal with pending transactions: reading at your own risk (--allow-dirty)".into(),
        );
    }
    if f.incompat & INCOMPAT_CASEFOLD != 0 {
        warnings.push("casefold present: names in folders marked for it are found whatever their case".into());
    }
    // mkfs sets both bits together; one line says it.
    if f.compat & COMPAT_ORPHAN_FILE != 0 || f.ro_compat & RO_ORPHAN_FILE != 0 {
        warnings.push("orphan_file present: its entries are finished before the first write".into());
    }
    if f.ro_compat & RO_HAS_SNAPSHOT != 0 {
        warnings.push("has_snapshot: old snapshots may confuse reading".into());
    }
    if f.ro_compat & RO_QUOTA != 0 {
        warnings.push("quota present: usage is kept, limits are not enforced".into());
    }
    if f.ro_compat & RO_PROJECT != 0 {
        warnings.push("project quotas: usage is kept, limits are not enforced".into());
    }
    if f.ro_compat & RO_VERITY != 0 {
        warnings.push("verity present: files with fs-verity are not verified".into());
    }
    if f.ro_compat & RO_READONLY != 0 {
        warnings.push("readonly marker present: the volume is flagged read-only".into());
    }
    Ok(warnings)
}

/// Block where the group descriptors start: the one after the primary
/// superblock, which is block 1 with 1 KiB blocks even when `bigalloc`
/// makes the first data block 0.
pub fn gdt_start(sb: &SuperBlock) -> u64 {
    let sb_block = u64::from(sb.log_block_size == 0);
    u64::from(sb.first_data_block).max(sb_block) + 1
}

/// Block of the descriptor table's block `index` (`per_block` descriptors in
/// each). With meta_bg each later block sits in the first group of the ones it
/// describes. `None`: the number does not fit.
pub fn gdt_block(sb: &SuperBlock, index: u64, per_block: u64) -> Option<u64> {
    if !in_meta_bg(sb, index) {
        return gdt_start(sb).checked_add(index);
    }
    let group = index.checked_mul(per_block)?;
    let copy = has_super_copy(sb, group);
    group
        .checked_mul(sb.blocks_per_group)?
        .checked_add(u64::from(sb.first_data_block) + u64::from(copy))
}

/// Whether block `index` of the descriptor table is placed by meta_bg.
pub fn in_meta_bg(sb: &SuperBlock, index: u64) -> bool {
    sb.features.incompat & INCOMPAT_META_BG != 0 && index >= sb.first_meta_bg()
}

/// Whether group `g` holds a copy of the superblock and descriptors.
pub fn has_super_copy(sb: &SuperBlock, g: u64) -> bool {
    if g == 0 {
        return true;
    }
    if sb.features.compat & COMPAT_SPARSE_SUPER2 != 0 {
        // sparse_super2 names its two backup groups.
        return g == u64::from(le32(&sb.raw, 0x24C)) || g == u64::from(le32(&sb.raw, 0x250));
    }
    if sb.features.ro_compat & RO_SPARSE_SUPER == 0 || g == 1 {
        return true;
    }
    [3u64, 5, 7].iter().any(|&base| {
        let mut p = base;
        while p < g {
            p = p.saturating_mul(base);
        }
        p == g
    })
}

/// Checksum seed (metadata_csum): uses `s_checksum_seed` when present;
/// otherwise derives it from the UUID — `crc32c_le(~0, uuid)`, without a
/// final xor.
pub fn checksum_seed(sb: &SuperBlock) -> u32 {
    if sb.features.incompat & INCOMPAT_CSUM_SEED != 0 && sb.checksum_seed != 0 {
        sb.checksum_seed
    } else {
        crc32c_raw(0xFFFF_FFFF, &sb.uuid)
    }
}

pub fn uuid_display(sb: &SuperBlock) -> String {
    uuid_text(&sb.uuid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(compat: u32, incompat: u32, ro: u32) -> FeatureFlags {
        FeatureFlags {
            compat,
            incompat,
            ro_compat: ro,
        }
    }

    /// The regression behind the user's test disk: modern e2fsprogs (1.47+)
    /// marks ext4 volumes with `orphan_file` (ro_compat bit 16). The volume
    /// must open read-only (and for writing, too: the feature is known and
    /// the orphan file is ignored), never with the blanket refusal.
    #[test]
    fn orphan_file_is_a_known_ro_compat_feature() {
        let modern = flags(
            COMPAT_ORPHAN_FILE,
            INCOMPAT_EXTENTS | INCOMPAT_64BIT | INCOMPAT_FLEX_BG,
            RO_SPARSE_SUPER | RO_LARGE_FILE | RO_METADATA_CSUM | RO_ORPHAN_FILE,
        );
        let warns = check_support(modern, false, false).expect("modern ext4 must open read-only");
        assert!(warns.iter().any(|w| w.contains("orphan_file")));
        // Write mode is also fine: the bit is known and the file is ignored.
        let _ = check_support(modern, false, true).expect("modern ext4 must open for writing");
    }

    /// Unknown ro_compat bits do not refuse a READ open (that is what
    /// ro_compat means); they only refuse writing.
    #[test]
    fn unknown_ro_compat_reads_but_writes_are_refused() {
        let f = flags(
            0,
            INCOMPAT_EXTENTS | INCOMPAT_FLEX_BG,
            RO_SPARSE_SUPER | RO_METADATA_CSUM | (1 << 24), // bit we do not know
        );
        let warns = check_support(f, false, false).expect("unknown ro_compat must allow reading");
        assert!(warns.iter().any(|w| w.contains("read-only")));
        let err = check_support(f, false, true).expect_err("unknown ro_compat must refuse writing");
        assert!(matches!(err, FsError::Unsupported(m) if m.contains("read-only")));
    }

    /// Unknown incompat bits keep refusing even a read open.
    #[test]
    fn unknown_incompat_refuses_everything() {
        let f = flags(0, INCOMPAT_EXTENTS | (1 << 20), RO_SPARSE_SUPER);
        assert!(check_support(f, false, false).is_err());
        assert!(check_support(f, false, true).is_err());
    }
}

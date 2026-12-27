//! Deleted file recovery for F2FS. Read only: the volume is never written.
//!
//! F2FS writes out of place, so deleting a file only drops its node ids from
//! the NAT and clears its blocks in the SIT: the node blocks and the data
//! blocks stay where they were until the segment is cleaned and written over.
//! How sure each source is:
//! - inode nodes found in blocks that are free now (a sweep of the main area
//!   that reads only blocks the SIT calls invalid). A copy that is not the
//!   one the NAT points to, whose node id is free (or was given to another
//!   file: the generation differs), is a deleted file. The newest copy (by
//!   the checkpoint version in its footer) is used. Its direct, indirect and
//!   double indirect nodes are found the same way, by node id and owner;
//! - the older checkpoint pack: its NAT (the other copy of each NAT block and
//!   its journal) names the node blocks a file had at that checkpoint. The
//!   checkpoint saw the file whole, so this is the surest of the free-space
//!   sources, but it is as old as that checkpoint;
//! - inodes on the orphan list (deleted while open): still in the NAT and
//!   complete, until the volume is mounted again;
//! - directory entries that were unlinked (the bit is clear, the entry stays,
//!   and its name hash proves it), in live folders, in the folders of deleted
//!   ones and in older copies of folder blocks. They name files whose inode
//!   copy is lost (metadata only) and folders and files whose inode keeps no
//!   name.
//!
//! A data block is called intact only when the SIT says it is free now, and
//! the summary (SSA) of its segment still names the node and the slot the
//! file had it in; a block whose summary names another owner was reused. A
//! summary that is blank (the segment is still open) cannot say: the block
//! is taken as intact and the file is marked unverified. A block used and
//! freed again by something that left no trace cannot be told from an
//! untouched one: that is what the confidence says. Where two deleted files
//! claim a block, the one deleted earlier loses it.

#[path = "fs_f2fs_undel_files.rs"]
mod files;
#[path = "fs_f2fs_undel_out.rs"]
mod out;
#[path = "fs_f2fs_undel_scan.rs"]
mod scan;
#[path = "fs_f2fs_undel_tree.rs"]
mod tree;

use super::F2fsFs;
use super::compress;
use super::dir::{self, Area, Dentry};
use super::layout::*;
use super::node::*;
use super::write::Seg;
use crate::undel_core::{Candidate, Native, Progress, Scan, Undelete, WriteReport};

/// A piece of a file: `len` file blocks from `fofs` in blocks from `addr`.
/// A lost piece is not read (its address may be 0: the node that held it was
/// not found).
#[derive(Clone, Copy, Debug)]
pub(super) struct Run {
    pub fofs: u64,
    pub addr: u32,
    pub len: u64,
    pub lost: bool,
}

/// A compressed cluster: the blocks of compressed data, from the cluster
/// that starts at file block `fofs`.
#[derive(Clone, Debug)]
pub(super) struct Cluster {
    pub fofs: u64,
    pub blocks: Vec<u32>,
    pub lost: bool,
}

/// What the copy of a candidate needs.
#[derive(Clone, Debug, Default)]
pub(super) struct FNative {
    pub runs: Vec<Run>,
    pub clusters: Vec<Cluster>,
    /// (algorithm, log2 of the cluster size, data checksums) of a
    /// compressed file.
    pub comp: Option<(u8, u32, bool)>,
}

impl Undelete for F2fsFs {
    fn undelete_scan(&self, progress: Progress<'_>) -> crate::fs_core::Result<Scan> {
        files::run(self, progress)
    }

    fn undelete_write(
        &self,
        c: &Candidate,
        file: &mut std::fs::File,
        cancel: &dyn Fn() -> bool,
        done: &mut dyn FnMut(u64),
    ) -> crate::fs_core::Result<WriteReport> {
        out::write(self, c, file, cancel, done)
    }

    fn undelete_scope(&self) -> &'static str {
        "inode nodes in free space, the older checkpoint, orphan inodes and folder entries"
    }
}

/// Keeps `native` in a candidate.
pub(super) fn native(n: FNative) -> Native {
    Native::new(n)
}

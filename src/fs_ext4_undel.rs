//! Deleted file recovery for ext2, ext3 and ext4. Read only: the volume is
//! never written; what is found is copied to a folder of the host.
//!
//! Where a deleted file can still be found:
//! - the inode table: a freed inode keeps its times, owner and, depending on
//!   who deleted the file, its block pointers or extents (ext2 and the
//!   e2fsprogs tools leave them; the Linux kernel zeroes them on ext3/ext4);
//! - the journal: older copies of the inode table block, of the directory
//!   blocks and of the indirect and extent blocks, taken from the log of
//!   JBD2 (also an external journal, and the fast commit area), show the
//!   inode as it was before it was deleted;
//! - directory blocks: an unlinked entry stays in the slack of the record
//!   before it, so the name and the parent can be read back;
//! - the extent header of a freed inode may be emptied while the entries stay.
//!
//! Every candidate is judged: its blocks are *fully recoverable* only when
//! none of them is taken now (current block bitmap, a live inode, metadata,
//! another deleted file that was written later); a file with some of its
//! blocks taken is *partly overwritten*; one with nothing left to read is
//! *metadata only*. Overwritten data is never presented as good: those
//! blocks are left out of the extracted file (read as zeros).

#[path = "fs_ext4_undel_dir.rs"]
mod dir;
#[path = "fs_ext4_undel_jrnl.rs"]
mod jrnl;
#[path = "fs_ext4_undel_map.rs"]
mod map;
#[path = "fs_ext4_undel_out.rs"]
mod out;
#[path = "fs_ext4_undel_scan.rs"]
mod scan;


pub use map::Run;
pub use out::WriteReport;

// The vocabulary every engine's search shares lives in `undel_core`.
pub use crate::undel_core::{
    Candidate, JournalInfo, Kind, NOTE_CIPHERTEXT, NOTE_CONFLICT, NOTE_INCOMPLETE, NOTE_REMNANTS,
    NOTE_SIZE_ESTIMATED, NOTE_UNVERIFIED, Native, Origin, Phase, Progress, Scan, State, Step,
    placeholder_name, report,
};

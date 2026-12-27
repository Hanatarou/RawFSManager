//! Zoned devices. A host-managed zoned device takes writes only at the write
//! pointer of a zone, one after the other. The F2FS log already appends
//! inside a section (a section is a zone), but the engine writes its blocks
//! in whatever order a change produces them, and a block it took may never
//! be written (it is freed in the same change). So the writes to a zoned
//! device wait here: a block is *reserved* (zeros) the moment the log takes
//! it, the real content replaces the zeros, and `flush` writes everything in
//! block order, one run after the other. Reads see what is waiting.
//!
//! A large change waits on the host's disk, not in memory: past
//! [`IN_MEMORY`] blocks the rest go to a temporary file that is gone when it
//! is closed. Nothing reaches the device before `flush`.

use crate::sync_util::unpoisoned;
use std::sync::atomic::{AtomicU64, Ordering};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

use crate::disk::DiskSource;

const BS: usize = 4096;

/// Most blocks with content kept in memory (64 MiB).
const IN_MEMORY: usize = 16 << 10;

/// Where the content of a waiting block is.
enum Slot {
    /// Reserved and not written yet.
    Zeros,
    Memory(Vec<u8>),
    /// At this byte of the temporary file.
    File(u64),
}

#[derive(Default)]
struct Waiting {
    map: BTreeMap<u64, Slot>,
    in_memory: usize,
    spill: Option<File>,
    spilled: u64,
}

/// Blocks waiting for the device, by block number on the device.
#[derive(Default)]
pub struct Pending {
    waiting: Mutex<Waiting>,
}

impl Pending {
    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        unpoisoned(&self.waiting)
    }
    pub fn reserve(&self, block: u64) {
        self.lock().map.entry(block).or_insert(Slot::Zeros);
    }
    pub fn clear(&self) {
        *self.lock() = Waiting::default();
    }
}

impl Waiting {
    fn put(&mut self, block: u64, data: &[u8]) -> io::Result<()> {
        match self.map.get_mut(&block) {
            Some(Slot::Memory(m)) => m.copy_from_slice(data),
            Some(&mut Slot::File(at)) => write_spill(&mut self.spill, at, data)?,
            _ if self.in_memory < IN_MEMORY => {
                self.map.insert(block, Slot::Memory(data.to_vec()));
                self.in_memory += 1;
            }
            _ => {
                let at = self.spilled;
                write_spill(&mut self.spill, at, data)?;
                self.spilled += BS as u64;
                self.map.insert(block, Slot::File(at));
            }
        }
        Ok(())
    }
}

fn write_spill(spill: &mut Option<File>, at: u64, data: &[u8]) -> io::Result<()> {
    let file = match spill {
        Some(f) => f,
        None => spill.insert(temporary()?),
    };
    file.seek(SeekFrom::Start(at))?;
    file.write_all(data)
}

/// Copies a waiting block into `out`.
fn content(slot: &Slot, spill: &mut Option<File>, out: &mut [u8]) -> io::Result<()> {
    match slot {
        Slot::Zeros => out.fill(0),
        Slot::Memory(m) => out.copy_from_slice(m),
        Slot::File(at) => {
            let file = spill.as_mut().ok_or_else(|| io::Error::other("the temporary file of a zoned write is gone"))?;
            file.seek(SeekFrom::Start(*at))?;
            file.read_exact(out)?;
        }
    }
    Ok(())
}

/// A new file in the temporary folder that leaves nothing behind.
fn temporary() -> io::Result<File> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir();
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("RawFSManager-zoned-{}-{n}.tmp", std::process::id()));
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
            o.share_mode(0).custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
        }
        match o.open(&path) {
            Ok(f) => {
                #[cfg(not(windows))]
                std::fs::remove_file(&path)?;
                return Ok(f);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// Where a zoned device sits in the volume's block numbers.
pub struct Handle {
    pub pending: Arc<Pending>,
    pub start_blk: u32,
    pub end_blk: u32,
    /// Byte offset of the device's first block on the device.
    pub base: u64,
}

impl Handle {
    pub fn covers(&self, blk: u32) -> bool {
        (self.start_blk..self.end_blk).contains(&blk)
    }
    /// Reserves volume block `blk` (must be covered).
    pub fn reserve(&self, blk: u32) {
        self.pending
            .reserve(self.base / BS as u64 + u64::from(blk - self.start_blk));
    }
}

pub struct ZonedDev {
    inner: Box<dyn DiskSource>,
    pending: Arc<Pending>,
    /// Blocks in a zone, and the device block where the first zone starts.
    zone_blocks: u64,
    origin: u64,
}

impl ZonedDev {
    pub fn new(
        inner: Box<dyn DiskSource>,
        zone_blocks: u64,
        origin: u64,
    ) -> (ZonedDev, Arc<Pending>) {
        let pending = Arc::new(Pending::default());
        (
            ZonedDev {
                inner,
                pending: pending.clone(),
                zone_blocks,
                origin,
            },
            pending,
        )
    }
}

impl DiskSource for ZonedDev {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read_at(offset, buf)?;
        let mut waiting = self.pending.lock();
        let Waiting { map, spill, .. } = &mut *waiting;
        if map.is_empty() || n == 0 {
            return Ok(n);
        }
        let first = offset / BS as u64;
        let last = (offset + n as u64 - 1) / BS as u64;
        let mut data = [0u8; BS];
        for (&b, slot) in map.range(first..=last) {
            content(slot, spill, &mut data)?;
            let bstart = b * BS as u64;
            let from = bstart.max(offset);
            let to = (bstart + BS as u64).min(offset + n as u64);
            buf[(from - offset) as usize..(to - offset) as usize]
                .copy_from_slice(&data[(from - bstart) as usize..(to - bstart) as usize]);
        }
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return self.inner.write_at(offset, buf);
        }
        if !offset.is_multiple_of(BS as u64) || !buf.len().is_multiple_of(BS) {
            return Err(io::Error::other("a zoned device takes whole blocks only"));
        }
        let mut waiting = self.pending.lock();
        for (i, chunk) in buf.chunks(BS).enumerate() {
            waiting.put(offset / BS as u64 + i as u64, chunk)?;
        }
        Ok(buf.len())
    }

    /// Writes the waiting blocks in block order, each run in one write.
    fn flush(&self) -> io::Result<()> {
        let mut taken = std::mem::take(&mut *self.pending.lock());
        let mut data = [0u8; BS];
        let mut run: Vec<u8> = Vec::new();
        let mut run_at = 0u64;
        let mut next = 0u64;
        for (b, slot) in std::mem::take(&mut taken.map) {
            content(&slot, &mut taken.spill, &mut data)?;
            // A write never crosses the end of a zone; a long run goes in
            // parts.
            if !run.is_empty() && (b != next || (b - self.origin).is_multiple_of(self.zone_blocks) || run.len() >= 8 << 20) {
                crate::disk::write_all_at(&*self.inner, run_at, &run)?;
                run.clear();
            }
            if run.is_empty() {
                run_at = b * BS as u64;
            }
            run.extend_from_slice(&data);
            next = b + 1;
        }
        if !run.is_empty() {
            crate::disk::write_all_at(&*self.inner, run_at, &run)?;
        }
        self.inner.flush()
    }

    fn size(&self) -> io::Result<u64> {
        self.inner.size()
    }
}


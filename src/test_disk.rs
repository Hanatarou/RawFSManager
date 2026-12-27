//! A disk in memory, for the unit tests.

use crate::disk::DiskSource;
use crate::sync_util::unpoisoned;
use std::io;
use std::sync::{Arc, Mutex};

/// The bytes of a disk; writes past its end are refused.
pub(crate) struct Mem(Mutex<Vec<u8>>);

impl Mem {
    pub(crate) fn new(image: Vec<u8>) -> Mem {
        Mem(Mutex::new(image))
    }
}

impl DiskSource for Mem {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let g = unpoisoned(&self.0);
        let at = usize::try_from(offset).unwrap_or(usize::MAX).min(g.len());
        let n = buf.len().min(g.len() - at);
        buf[..n].copy_from_slice(&g[at..at + n]);
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let mut g = unpoisoned(&self.0);
        let at = usize::try_from(offset).unwrap_or(usize::MAX);
        let Some(end) = at.checked_add(buf.len()).filter(|&end| end <= g.len()) else {
            return Err(io::Error::other("past the end"));
        };
        g[at..end].copy_from_slice(buf);
        Ok(buf.len())
    }

    fn size(&self) -> io::Result<u64> {
        Ok(unpoisoned(&self.0).len() as u64)
    }
}

/// Shares the image between a test and the source it hands out.
pub(crate) struct Shared(pub(crate) Arc<Mem>);

impl DiskSource for Shared {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        self.0.write_at(offset, buf)
    }

    fn size(&self) -> io::Result<u64> {
        self.0.size()
    }
}

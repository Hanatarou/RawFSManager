//! Copying a recovered F2FS file out: blocks are read straight from the
//! volume, holes stay unwritten (the file is sparse), blocks something else
//! took and clusters that do not decompress are left as zeros.

use std::io::{Seek, SeekFrom, Write};

use super::*;
use crate::fs_core::{FsError, Result};
use crate::undel_core::WriteReport;

/// Bytes read per request.
const CHUNK: u64 = 1 << 20;

fn put(file: &mut std::fs::File, at: u64, data: &[u8], size: u64) -> Result<u64> {
    if at >= size {
        return Ok(0);
    }
    let n = data.len().min((size - at) as usize);
    file.seek(SeekFrom::Start(at)).map_err(FsError::Io)?;
    file.write_all(&data[..n]).map_err(FsError::Io)?;
    Ok(n as u64)
}

pub(super) fn write(
    fs: &F2fsFs,
    c: &Candidate,
    file: &mut std::fs::File,
    cancel: &dyn Fn() -> bool,
    done: &mut dyn FnMut(u64),
) -> Result<WriteReport> {
    let mut rep = WriteReport::default();
    let Some(nat) = c.content::<FNative>("f2fs")? else {
        return Ok(rep);
    };
    let vol = &fs.vol;
    let g = &vol.g;
    let bs = g.bs as u64;
    let size = c.size;
    file.set_len(size).map_err(FsError::Io)?;
    rep.ciphertext = c.encrypted;
    if let Some(data) = &c.inline {
        let n = put(file, 0, data, size)?;
        rep.written += n;
        done(n);
        return Ok(rep);
    }
    let size_blocks = size.div_ceil(bs);
    let per_chunk = (CHUNK / bs).max(1);
    for r in &nat.runs {
        if r.fofs >= size_blocks {
            continue;
        }
        let len = r.len.min(size_blocks - r.fofs);
        if r.lost {
            rep.zero_blocks += len;
            continue;
        }
        if !g.in_main(r.addr) || !g.in_main(r.addr + (len - 1) as u32) {
            return Err(FsError::Corrupt("f2fs: recovered run is outside the main area".into()));
        }
        let mut at = 0u64;
        while at < len {
            if cancel() {
                rep.cancelled = true;
                return Ok(rep);
            }
            let n = per_chunk.min(len - at);
            let mut buf = vec![0u8; (n * bs) as usize];
            vol.read_blocks(r.addr + at as u32, &mut buf)?;
            let wrote = put(file, (r.fofs + at) * bs, &buf, size)?;
            rep.written += wrote;
            done(wrote);
            at += n;
        }
    }
    let Some((alg, log, check)) = nat.comp else {
        return Ok(rep);
    };
    let cs = 1u64 << log;
    for cl in &nat.clusters {
        if cancel() {
            rep.cancelled = true;
            return Ok(rep);
        }
        let blocks = cs.min(size_blocks.saturating_sub(cl.fofs));
        if blocks == 0 {
            continue;
        }
        let data = if cl.lost || cl.blocks.iter().any(|&b| !g.in_main(b)) {
            None
        } else {
            let mut raw = vec![0u8; cl.blocks.len() * g.bs];
            let ok = cl.blocks.iter().enumerate().all(|(i, &b)| vol.read_blocks(b, &mut raw[i * g.bs..(i + 1) * g.bs]).is_ok());
            ok.then(|| compress::decompress_cluster(alg, &raw, (cs * bs) as usize, check).ok()).flatten()
        };
        match data {
            Some(d) => {
                let wrote = put(file, cl.fofs * bs, &d, size)?;
                rep.written += wrote;
                done(wrote);
            }
            None => rep.zero_blocks += blocks,
        }
    }
    Ok(rep)
}

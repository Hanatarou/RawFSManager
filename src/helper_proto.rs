//! helper_proto — the language the program speaks with its elevated helper.
//!
//! Opening a physical disk needs Administrator rights, and the window that
//! takes drops from Explorer must not have them (Windows keeps a drag from
//! reaching an elevated window). So the program starts without elevation and,
//! when a disk has to be opened, starts a second copy of itself with
//! Administrator rights. That helper opens the disk, locks and dismounts its
//! volumes, and hands the open handle over to the program; the program then
//! reads and writes through the handle itself, with nothing copied through
//! the pipe.
//!
//! This module is the portable part: the requests, the answers and their
//! byte layout (little endian, strings as a length and UTF-8), with the loop
//! that serves requests and the call that makes one. What a request does on
//! Windows is supplied by the [`Handler`].

use crate::volume_lock::LockFail;
use std::io::{self, Read, Write};

/// Longest string accepted on the wire (a device path, a message).
const MAX_STR: usize = 4096;
/// Most names in an answer.
const MAX_NAMES: usize = 4096;

/// What the program asks of the helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Open a device for reading, or for reading and writing (the helper
    /// then also prepares it for writing: extended I/O, the lock of a volume).
    Open { path: String, write: bool },
    /// Lock and dismount the volumes on `[base, base + len)` of a disk.
    Acquire { path: String, base: u64, len: u64 },
    /// Unlock everything `Acquire` locked.
    ReleaseAll,
    /// Names of the volumes held locked.
    HeldNames,
    /// Keep what is held apart from `ReleaseAll`; answers `Count` with its
    /// number.
    Detach,
    /// Unlock what `Detach` kept under that number.
    ReleaseDetached(u64),
}

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// An I/O error: the system code (0 if none) and its text.
    Io(i32, String),
    /// A volume that could not be locked.
    Lock(LockFail),
}

/// The helper's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The handle, as it is in the program's own process.
    Handle(u64),
    /// How many volumes were taken.
    Count(u64),
    /// Names of volumes.
    Names(Vec<String>),
    /// Done, nothing to return.
    Done,
    /// The request failed.
    Fail(Failure),
}

/// What the helper does for each request. `Open` returns the handle already
/// moved into the program's process.
pub trait Handler {
    fn open(&mut self, path: &str, write: bool) -> Result<u64, Failure>;
    fn acquire(&mut self, path: &str, base: u64, len: u64) -> Result<u64, Failure>;
    fn release_all(&mut self);
    fn held_names(&mut self) -> Vec<String>;
    fn detach(&mut self) -> u64;
    fn release_detached(&mut self, id: u64);
}

fn put_u64<W: Write>(w: &mut W, v: u64) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn put_str<W: Write>(w: &mut W, s: &str) -> io::Result<()> {
    let b = s.as_bytes();
    // A cut string would name another thing (or split a character): refuse instead.
    if b.len() > MAX_STR {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a string is too long for the helper protocol"));
    }
    w.write_all(&(b.len() as u32).to_le_bytes())?;
    w.write_all(b)
}

fn get_u8<R: Read>(r: &mut R) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn get_u64<R: Read>(r: &mut R) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn get_str<R: Read>(r: &mut R) -> io::Result<String> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    let n = u32::from_le_bytes(b) as usize;
    if n > MAX_STR {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "string too long"));
    }
    let mut s = vec![0u8; n];
    r.read_exact(&mut s)?;
    String::from_utf8(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8"))
}

/// Writes a request.
pub fn write_request<W: Write>(w: &mut W, q: &Request) -> io::Result<()> {
    match q {
        Request::Open { path, write } => {
            w.write_all(&[1, u8::from(*write)])?;
            put_str(w, path)?;
        }
        Request::Acquire { path, base, len } => {
            w.write_all(&[2])?;
            put_str(w, path)?;
            put_u64(w, *base)?;
            put_u64(w, *len)?;
        }
        Request::ReleaseAll => w.write_all(&[3])?,
        Request::HeldNames => w.write_all(&[4])?,
        Request::Detach => w.write_all(&[5])?,
        Request::ReleaseDetached(id) => {
            w.write_all(&[6])?;
            put_u64(w, *id)?;
        }
    }
    w.flush()
}

/// Reads a request; `Ok(None)` when the other side closed the pipe.
pub fn read_request<R: Read>(r: &mut R) -> io::Result<Option<Request>> {
    let mut op = [0u8; 1];
    if r.read(&mut op)? == 0 {
        return Ok(None);
    }
    Ok(Some(match op[0] {
        1 => {
            let write = get_u8(r)? != 0;
            Request::Open { path: get_str(r)?, write }
        }
        2 => Request::Acquire { path: get_str(r)?, base: get_u64(r)?, len: get_u64(r)? },
        3 => Request::ReleaseAll,
        4 => Request::HeldNames,
        5 => Request::Detach,
        6 => Request::ReleaseDetached(get_u64(r)?),
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown request")),
    }))
}

/// Writes an answer.
pub fn write_reply<W: Write>(w: &mut W, a: &Reply) -> io::Result<()> {
    match a {
        Reply::Handle(h) => {
            w.write_all(&[1])?;
            put_u64(w, *h)?;
        }
        Reply::Count(n) => {
            w.write_all(&[2])?;
            put_u64(w, *n)?;
        }
        Reply::Names(v) => {
            if v.len() > MAX_NAMES {
                // Said, not cut short: the other end reads the list as whole.
                return Err(io::Error::new(io::ErrorKind::InvalidData, "too many names"));
            }
            w.write_all(&[3])?;
            w.write_all(&(v.len() as u32).to_le_bytes())?;
            for s in v {
                put_str(w, s)?;
            }
        }
        Reply::Done => w.write_all(&[4])?,
        Reply::Fail(Failure::Io(code, text)) => {
            w.write_all(&[5])?;
            w.write_all(&code.to_le_bytes())?;
            put_str(w, text)?;
        }
        Reply::Fail(Failure::Lock(l)) => {
            let (tag, a, b) = match l {
                LockFail::Access(a) => (6u8, a.as_str(), ""),
                LockFail::Busy(a) => (7, a.as_str(), ""),
                LockFail::Other(a, b) => (8, a.as_str(), b.as_str()),
            };
            w.write_all(&[tag])?;
            put_str(w, a)?;
            put_str(w, b)?;
        }
    }
    w.flush()
}

/// Reads an answer.
pub fn read_reply<R: Read>(r: &mut R) -> io::Result<Reply> {
    Ok(match get_u8(r)? {
        1 => Reply::Handle(get_u64(r)?),
        2 => Reply::Count(get_u64(r)?),
        3 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            let n = u32::from_le_bytes(b) as usize;
            if n > MAX_NAMES {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "too many names"));
            }
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                v.push(get_str(r)?);
            }
            Reply::Names(v)
        }
        4 => Reply::Done,
        5 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            Reply::Fail(Failure::Io(i32::from_le_bytes(b), get_str(r)?))
        }
        t @ 6..=8 => {
            let (a, b) = (get_str(r)?, get_str(r)?);
            Reply::Fail(Failure::Lock(match t {
                6 => LockFail::Access(a),
                7 => LockFail::Busy(a),
                _ => LockFail::Other(a, b),
            }))
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown answer")),
    })
}

/// Serves requests on `stream` until the other side closes it.
pub fn serve<S: Read + Write>(stream: &mut S, handler: &mut dyn Handler) -> io::Result<()> {
    while let Some(q) = read_request(stream)? {
        let a = match q {
            Request::Open { path, write } => match handler.open(&path, write) {
                Ok(h) => Reply::Handle(h),
                Err(f) => Reply::Fail(f),
            },
            Request::Acquire { path, base, len } => match handler.acquire(&path, base, len) {
                Ok(n) => Reply::Count(n),
                Err(f) => Reply::Fail(f),
            },
            Request::ReleaseAll => {
                handler.release_all();
                Reply::Done
            }
            Request::HeldNames => Reply::Names(handler.held_names()),
            Request::Detach => Reply::Count(handler.detach()),
            Request::ReleaseDetached(id) => {
                handler.release_detached(id);
                Reply::Done
            }
        };
        write_reply(stream, &a)?;
    }
    Ok(())
}

/// Makes one request and reads its answer.
pub fn call<S: Read + Write>(stream: &mut S, q: &Request) -> io::Result<Reply> {
    write_request(stream, q)?;
    read_reply(stream)
}

/// The I/O error a failed request stands for.
pub fn io_error(f: Failure) -> io::Error {
    match f {
        Failure::Io(code, _) if code != 0 => io::Error::from_raw_os_error(code),
        Failure::Io(_, text) => io::Error::other(text),
        Failure::Lock(l) => l.into_io(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn a_string_over_the_limit_is_refused_not_cut() {
        let mut out = Vec::new();
        put_str(&mut out, &"a".repeat(MAX_STR)).unwrap();
        assert_eq!(out.len(), 4 + MAX_STR);
        let mut out = Vec::new();
        assert!(put_str(&mut out, &"a".repeat(MAX_STR + 1)).is_err());
        assert!(out.is_empty(), "nothing is written for a string that is refused");
    }

    struct Fake {
        locked: Vec<String>,
        kept: Vec<String>,
    }

    impl Handler for Fake {
        fn open(&mut self, path: &str, write: bool) -> Result<u64, Failure> {
            match (path, write) {
                ("\\\\.\\PHYSICALDRIVE1", false) => Ok(0x44),
                ("\\\\.\\PHYSICALDRIVE1", true) => Ok(0x48),
                _ => Err(Failure::Io(5, "Access is denied.".into())),
            }
        }
        fn acquire(&mut self, path: &str, _: u64, _: u64) -> Result<u64, Failure> {
            if path.ends_with('9') {
                return Err(Failure::Lock(LockFail::Busy("D:".into())));
            }
            self.locked.push("D:".into());
            Ok(1)
        }
        fn release_all(&mut self) {
            self.locked.clear();
        }
        fn held_names(&mut self) -> Vec<String> {
            self.locked.clone()
        }
        fn detach(&mut self) -> u64 {
            self.kept = std::mem::take(&mut self.locked);
            7
        }
        fn release_detached(&mut self, id: u64) {
            if id == 7 {
                self.kept.clear();
            }
        }
    }

    fn pair() -> (UnixStream, std::thread::JoinHandle<()>) {
        let (a, mut b) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            serve(&mut b, &mut Fake { locked: Vec::new(), kept: Vec::new() }).unwrap();
        });
        (a, t)
    }

    #[test]
    fn requests_and_answers_round_trip() {
        let (mut a, t) = pair();
        let open = |a: &mut UnixStream, w| {
            call(a, &Request::Open { path: "\\\\.\\PHYSICALDRIVE1".into(), write: w }).unwrap()
        };
        assert_eq!(open(&mut a, false), Reply::Handle(0x44));
        assert_eq!(open(&mut a, true), Reply::Handle(0x48));
        let acq = Request::Acquire { path: "\\\\.\\PHYSICALDRIVE1".into(), base: 0, len: 0 };
        assert_eq!(call(&mut a, &acq).unwrap(), Reply::Count(1));
        assert_eq!(call(&mut a, &Request::HeldNames).unwrap(), Reply::Names(vec!["D:".into()]));
        assert_eq!(call(&mut a, &Request::ReleaseAll).unwrap(), Reply::Done);
        assert_eq!(call(&mut a, &Request::HeldNames).unwrap(), Reply::Names(vec![]));
        // What was detached survives `ReleaseAll` and goes with its number.
        assert_eq!(call(&mut a, &acq).unwrap(), Reply::Count(1));
        assert_eq!(call(&mut a, &Request::Detach).unwrap(), Reply::Count(7));
        assert_eq!(call(&mut a, &Request::ReleaseAll).unwrap(), Reply::Done);
        assert_eq!(call(&mut a, &Request::ReleaseDetached(7)).unwrap(), Reply::Done);
        drop(a);
        t.join().unwrap();
    }

    #[test]
    fn failures_keep_their_kind() {
        let (mut a, t) = pair();
        let r = call(&mut a, &Request::Open { path: "\\\\.\\PHYSICALDRIVE7".into(), write: false }).unwrap();
        assert_eq!(r, Reply::Fail(Failure::Io(5, "Access is denied.".into())));
        let acq = Request::Acquire { path: "\\\\.\\PHYSICALDRIVE9".into(), base: 4, len: 8 };
        assert_eq!(
            call(&mut a, &acq).unwrap(),
            Reply::Fail(Failure::Lock(LockFail::Busy("D:".into())))
        );
        drop(a);
        t.join().unwrap();
    }

    #[test]
    fn the_other_side_closing_ends_the_loop_and_junk_is_refused() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        a.write_all(&[99]).unwrap();
        assert!(read_request(&mut b).is_err());
        let mut long = vec![1u8, 0];
        long.extend_from_slice(&(MAX_STR as u32 + 1).to_le_bytes());
        a.write_all(&long).unwrap();
        assert!(read_request(&mut b).is_err());
        drop(a);
        assert_eq!(read_request(&mut b).unwrap(), None);
    }

    #[test]
    fn io_errors_come_back_as_the_system_error() {
        let e = io_error(Failure::Io(5, "x".into()));
        assert_eq!(e.raw_os_error(), Some(5));
        let e = io_error(Failure::Lock(LockFail::Access("D:".into())));
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    }
}

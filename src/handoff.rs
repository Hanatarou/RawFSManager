//! Handing a drag from one instance of the program to another, through a
//! pipe.
//!
//! The windows cannot be OLE drop targets (Explorer's calls never reach an
//! elevated process), so when the button is let go over a window of another
//! instance, the source connects to the pipe of that instance and streams the
//! dragged entries: nothing is extracted to disk first, each file goes from
//! the source's volume to the other volume once, a piece at a time.
//!
//! The conversation, all numbers little-endian:
//!
//! 1. the source sends the header: `MAGIC`, `VERSION`, the screen point where
//!    the drag ended, the number of entries and, for each, a flag (1 = folder),
//!    the size and the path (UTF-8, parts separated by `\`);
//! 2. the target answers one byte: 1 to receive, 0 to refuse (the user said
//!    no, nothing can be imported, a job is running);
//! 3. for each file of the list (not the folders), in order, the target says
//!    one byte once it has decided about it (a name already taken is asked
//!    there): 1 = send it, 0 = leave it out. After a 1 the source sends the
//!    bytes of that file, exactly its size. So the source sees nothing move,
//!    and shows no progress, until the user over there has decided, and never
//!    runs ahead of the target;
//! 4. the target ends with one byte: 1 when the import went through.
//!
//! This module is the part that does not touch the window system and works
//! over any `Read + Write`, so it is tested over a socket pair.
use crate::sync_util::unpoisoned;
use crate::app::{VirtualEntry, VirtualSource, VirtualStream};
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};

/// "RFMH".
pub const MAGIC: u32 = 0x484D_4652;
pub const VERSION: u32 = 3;
/// More entries than this, or a longer path, is not a drag of this program.
pub const MAX_ENTRIES: usize = 1 << 20;
pub const MAX_PATH: u32 = 8192;
/// All the paths of one hand-over together: what a header may make us hold.
pub const MAX_PATH_BYTES: u64 = 64 << 20;
/// The size of the pieces the bytes travel in.
pub const PIECE: usize = 256 * 1024;

/// The name of the pipe of the instance running as process `pid`.
pub fn pipe_name(pid: u32) -> String {
    format!(r"\\.\pipe\RawFSManager-{pid}")
}

/// One entry of the drag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Boxed: a hand-over may name a million of them.
    pub path: Box<str>,
    pub is_dir: bool,
    pub size: u64,
}

/// What the source says before any byte of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    /// Where on the screen the drag ended.
    pub x: i32,
    pub y: i32,
    pub items: Vec<Item>,
}

fn bad(text: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text)
}

fn word(r: &mut impl Read) -> io::Result<[u8; 4]> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(b)
}

pub fn write_header(w: &mut impl Write, h: &Header) -> io::Result<()> {
    // what the other side would refuse is told here, where it can be said
    let path_bytes: u64 = h.items.iter().map(|it| it.path.len() as u64).sum();
    if h.items.len() > MAX_ENTRIES
        || path_bytes > MAX_PATH_BYTES
        || h.items.iter().any(|it| it.path.is_empty() || it.path.len() > MAX_PATH as usize)
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "hand-over list too long"));
    }
    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC.to_le_bytes());
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&h.x.to_le_bytes());
    out.extend_from_slice(&h.y.to_le_bytes());
    let count = |n: usize| u32::try_from(n).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "hand-over list too long"));
    out.extend_from_slice(&count(h.items.len())?.to_le_bytes());
    for it in &h.items {
        out.push(u8::from(it.is_dir));
        out.extend_from_slice(&it.size.to_le_bytes());
        out.extend_from_slice(&count(it.path.len())?.to_le_bytes());
        out.extend_from_slice(it.path.as_bytes());
    }
    w.write_all(&out)?;
    w.flush()
}

pub fn read_header(r: &mut impl Read) -> io::Result<Header> {
    if u32::from_le_bytes(word(r)?) != MAGIC {
        return Err(bad("not a hand-over"));
    }
    if u32::from_le_bytes(word(r)?) != VERSION {
        return Err(bad("another version of the program"));
    }
    let x = i32::from_le_bytes(word(r)?);
    let y = i32::from_le_bytes(word(r)?);
    let count = u32::from_le_bytes(word(r)?);
    if count as usize > MAX_ENTRIES {
        return Err(bad("too many entries"));
    }
    let mut items = Vec::with_capacity(count.min(4096) as usize);
    let mut path_bytes = 0u64;
    for _ in 0..count {
        let mut flag = [0u8; 1];
        r.read_exact(&mut flag)?;
        let mut size = [0u8; 8];
        r.read_exact(&mut size)?;
        let len = u32::from_le_bytes(word(r)?);
        if len == 0 || len > MAX_PATH {
            return Err(bad("a path of no use"));
        }
        path_bytes += u64::from(len);
        if path_bytes > MAX_PATH_BYTES {
            return Err(bad("too many entries"));
        }
        let mut path = vec![0u8; len as usize];
        r.read_exact(&mut path)?;
        items.push(Item {
            path: String::from_utf8(path).map_err(|_| bad("a path that is not text"))?.into_boxed_str(),
            is_dir: flag[0] != 0,
            size: u64::from_le_bytes(size),
        });
    }
    Ok(Header { x, y, items })
}

/// A word of the target that says nothing but "still here": sent while its
/// user is being asked something, so that the source can give up on silence.
pub const STILL_HERE: u8 = 2;

/// The target's next word, past the "still here" ones. `None`: the user
/// cancelled while it was awaited.
fn next_word<S: Read>(stream: &mut S, ready: &mut impl FnMut(&mut S) -> bool) -> io::Result<Option<u8>> {
    let mut word = [0u8; 1];
    loop {
        if !ready(stream) {
            return Ok(None);
        }
        stream.read_exact(&mut word)?;
        if word[0] != STILL_HERE {
            return Ok(Some(word[0]));
        }
    }
}

/// How a hand-over ended for the source.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The other instance did not take it (the user said no, or it could not).
    Refused,
    /// Everything went through.
    Done,
    /// The user cancelled on this side.
    Cancelled,
    /// The other instance ended the transfer after saying yes (its user
    /// cancelled, or it failed and says so there): the stream broke or the
    /// last byte was a no.
    Ended,
    /// Something failed; the text says what.
    Failed(String),
}

/// What `send` says while it works.
pub enum Told {
    /// The target said yes and decided about the first file.
    Accepted,
    /// Bytes just sent.
    Bytes(u64),
    /// A file (its index in the list) was sent whole (true) or left out.
    File(usize, bool),
}

/// The source's part over a connected `stream`: the header, the answer, then
/// each file as the target decides about it. `read(index, offset, buf)` reads
/// part of the file number `index` of the list, `stop()` tells the user
/// cancelled, `tell` reports what happens (see [`Told`]; `Accepted` comes once,
/// when the target asked for the first file, so after its yes and after what it
/// asked the user), and `ready` waits until the target's next word can be read
/// (false: the user cancelled meanwhile).
pub fn send<S: Read + Write>(
    stream: &mut S,
    header: &Header,
    mut read: impl FnMut(usize, u64, &mut [u8]) -> Result<usize, String>,
    stop: impl Fn() -> bool,
    mut tell: impl FnMut(Told),
    mut ready: impl FnMut(&mut S) -> bool,
) -> Outcome {
    let failed = |e: io::Error| Outcome::Failed(e.to_string());
    if let Err(e) = write_header(stream, header) {
        return failed(e);
    }
    match next_word(stream, &mut ready) {
        Ok(Some(1)) => {}
        Ok(Some(_)) => return Outcome::Refused,
        Ok(None) => return Outcome::Cancelled,
        Err(e) => return failed(e),
    }
    let mut accepted = false;
    // From here on, a stream that breaks or an import that says it did not
    // finish means the other instance ended the transfer; why is shown there.
    let ended = |_: io::Error| Outcome::Ended;
    let mut buf = vec![0u8; PIECE];
    for (index, item) in header.items.iter().enumerate() {
        if item.is_dir {
            continue;
        }
        // The target's word on this file.
        let word = match next_word(stream, &mut ready) {
            Ok(Some(word)) => word,
            Ok(None) => return Outcome::Cancelled,
            Err(e) => return ended(e),
        };
        if word != 1 {
            tell(Told::File(index, false));
            continue;
        }
        if !accepted {
            accepted = true;
            tell(Told::Accepted);
        }
        let mut offset = 0u64;
        while offset < item.size {
            if stop() {
                return Outcome::Cancelled;
            }
            let want = (item.size - offset).min(PIECE as u64) as usize;
            match read(index, offset, &mut buf[..want]) {
                Ok(0) => return Outcome::Failed(format!("{}: shorter than listed", item.path)),
                Ok(n) => {
                    if let Err(e) = stream.write_all(&buf[..n]) {
                        return ended(e);
                    }
                    offset += n as u64;
                    tell(Told::Bytes(n as u64));
                }
                Err(e) => return Outcome::Failed(format!("{}: {e}", item.path)),
            }
        }
        tell(Told::File(index, true));
        if stop() {
            return Outcome::Cancelled;
        }
    }
    if let Err(e) = stream.flush() {
        return ended(e);
    }
    match next_word(stream, &mut ready) {
        Ok(Some(1)) => Outcome::Done,
        Ok(Some(_)) => Outcome::Ended,
        Ok(None) => Outcome::Cancelled,
        Err(e) => ended(e),
    }
}

/// Answers a header that was read: 1 to receive the bytes, 0 to refuse.
pub fn answer<S: Write>(stream: &mut S, accept: bool) -> io::Result<()> {
    stream.write_all(&[u8::from(accept)])?;
    stream.flush()
}

/// The entries of a header as the import wants them.
pub fn virtual_entries(h: &Header) -> Vec<VirtualEntry> {
    h.items
        .iter()
        .enumerate()
        .map(|(index, it)| VirtualEntry {
            index,
            path: it.path.to_string(),
            is_dir: it.is_dir,
            size: (!it.is_dir).then_some(it.size),
        })
        .collect()
}

/// Where the import reads the files: the stream of an accepted hand-over.
/// The source sends a file only after `decide` said yes to it, so what the
/// import leaves out (a name conflict it skips) is never sent.
///
/// For one thread only: a read holds the lock of the stream while it blocks
/// on the pipe.
pub struct StreamSource<S> {
    shared: Arc<Mutex<Inner<S>>>,
}

struct Inner<S> {
    stream: S,
    items: Vec<Item>,
    /// The first entry the source has not been told about yet.
    next: usize,
    /// The bytes of the file said yes to that are still to come.
    left: u64,
    /// The thread that uses the stream, noted by its first use.
    #[cfg(debug_assertions)]
    user: Option<std::thread::ThreadId>,
}

/// The stream, for the one thread that uses it: another would wait on the
/// pipe for as long as a read takes.
fn held<S>(shared: &Mutex<Inner<S>>) -> std::sync::MutexGuard<'_, Inner<S>> {
    #[cfg_attr(not(debug_assertions), allow(unused_mut))]
    let mut inner = unpoisoned(shared);
    #[cfg(debug_assertions)]
    {
        let me = std::thread::current().id();
        debug_assert_eq!(*inner.user.get_or_insert(me), me, "a StreamSource is for one thread");
    }
    inner
}

impl<S: Read + Write> Inner<S> {
    /// Takes `count` bytes from the stream and drops them.
    fn discard(&mut self, mut count: u64) -> io::Result<()> {
        let mut sink = [0u8; 16 * 1024];
        while count > 0 {
            let n = count.min(sink.len() as u64) as usize;
            self.stream.read_exact(&mut sink[..n])?;
            count -= n as u64;
        }
        Ok(())
    }

    /// Tells the source to leave out the files from `next` up to, not
    /// including, `until`.
    fn leave_out(&mut self, until: usize) -> io::Result<()> {
        for i in self.next..until.min(self.items.len()) {
            if !self.items[i].is_dir {
                self.stream.write_all(&[0])?;
            }
        }
        self.next = self.next.max(until);
        Ok(())
    }

    /// The word about entry `index`: its bytes follow when `send`. The files
    /// before it that were not said yes to are left out.
    fn decide(&mut self, index: usize, send: bool) -> io::Result<()> {
        if index < self.next || index >= self.items.len() || self.items[index].is_dir {
            return Err(bad("the entry is not where the stream is"));
        }
        // What the import did not read of the last file is still on the way.
        let rest = std::mem::take(&mut self.left);
        self.discard(rest)?;
        self.leave_out(index)?;
        self.stream.write_all(&[u8::from(send)])?;
        self.stream.flush()?;
        self.next = index + 1;
        if send {
            self.left = self.items[index].size;
        }
        Ok(())
    }
}

impl<S: Read + Write + Send + 'static> StreamSource<S> {
    /// Accepts the hand-over of `header` on `stream`: answers 1 and returns
    /// the source of its bytes.
    pub fn accept(mut stream: S, header: &Header) -> io::Result<Self> {
        answer(&mut stream, true)?;
        Ok(StreamSource {
            shared: Arc::new(Mutex::new(Inner {
                stream,
                items: header.items.clone(),
                next: 0,
                left: 0,
                #[cfg(debug_assertions)]
                user: None,
            })),
        })
    }

    /// Says what is to be done with entry `index` (see `Inner::decide`).
    ///
    /// The import is one thread: it decides an entry, then reads its
    /// `Piece` to the end or drops it. The state is behind a lock only to be
    /// shared with that piece, and a read holds it while the pipe blocks, so
    /// no other thread may call in.
    pub fn decide(&mut self, index: usize, send: bool) -> io::Result<()> {
        let mut inner = held(&self.shared);
        inner.decide(index, send)
    }
}

struct Piece<S> {
    shared: Arc<Mutex<Inner<S>>>,
}

impl<S: Read + Write> Read for Piece<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut inner = held(&self.shared);
        let n = (buf.len() as u64).min(inner.left) as usize;
        if n == 0 {
            return Ok(0);
        }
        let got = inner.stream.read(&mut buf[..n])?;
        if got == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        inner.left -= got as u64;
        Ok(got)
    }
}

impl<S: Read + Write + Send + 'static> VirtualSource for StreamSource<S> {
    fn begin(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn open(&mut self, index: usize) -> Result<VirtualStream, String> {
        let inner = held(&self.shared);
        match inner.items.get(index) {
            Some(item) if !item.is_dir => Ok(VirtualStream {
                reader: Box::new(Piece {
                    shared: self.shared.clone(),
                }),
                size: Some(item.size),
            }),
            _ => Err("the entry is not a file of the list".into()),
        }
    }

    fn decided(&mut self, index: usize, send: bool) -> Result<(), String> {
        self.decide(index, send).map_err(|e| e.to_string())
    }

    fn end(&mut self, ok: bool) {
        let mut inner = held(&self.shared);
        // The files not said yes to are left out; the last byte tells the
        // source how it went.
        let all = inner.items.len();
        if let Err(e) = inner.leave_out(all) {
            crate::applog::warn(&format!("drag hand-off: the files left out could not be told to the source: {e}"));
        }
        if let Err(e) = answer(&mut inner.stream, ok) {
            crate::applog::warn(&format!("drag hand-off: the outcome could not be told to the source: {e}"));
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn header() -> Header {
        Header {
            x: -12,
            y: 340,
            items: vec![
                Item { path: "docs".into(), is_dir: true, size: 0 },
                Item { path: "docs\\a.txt".into(), is_dir: false, size: 700_000 },
                Item { path: "docs\\empty".into(), is_dir: false, size: 0 },
                Item { path: "docs\\b.bin".into(), is_dir: false, size: 5 },
                Item { path: "c é.txt".into(), is_dir: false, size: 300_001 },
            ],
        }
    }

    /// The byte `k` of file `index`.
    fn byte(index: usize, k: u64) -> u8 {
        (index as u64 * 31 + k * 7 % 251) as u8
    }

    fn fake_read(index: usize, offset: u64, buf: &mut [u8]) -> Result<usize, String> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = byte(index, offset + i as u64);
        }
        Ok(buf.len())
    }

    #[test]
    fn the_header_comes_back_as_sent() {
        let mut bytes = Vec::new();
        write_header(&mut bytes, &header()).unwrap();
        assert_eq!(read_header(&mut bytes.as_slice()).unwrap(), header());
    }

    #[test]
    fn a_header_that_is_not_one_is_refused() {
        let mut bytes = Vec::new();
        write_header(&mut bytes, &header()).unwrap();
        let mut wrong = bytes.clone();
        wrong[0] ^= 1;
        assert!(read_header(&mut wrong.as_slice()).is_err());
        let mut version = bytes.clone();
        version[4] = 9;
        assert!(read_header(&mut version.as_slice()).is_err());
        // Cut short anywhere.
        for cut in [0, 5, 19, bytes.len() - 1] {
            assert!(read_header(&mut &bytes[..cut]).is_err(), "cut at {cut}");
        }
        // A count or a path that is too long.
        let mut count = bytes.clone();
        count[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(read_header(&mut count.as_slice()).is_err());
        let mut long = Vec::new();
        write_header(&mut long, &Header { x: 0, y: 0, items: vec![Item { path: "a".into(), is_dir: false, size: 1 }] }).unwrap();
        long[29..33].copy_from_slice(&(MAX_PATH + 1).to_le_bytes());
        assert!(read_header(&mut long.as_slice()).is_err());
    }

    /// Runs a whole hand-over over a socket pair: the receiver reads the
    /// entries in `take` (indexes of the list) and says no to the others.
    fn run(take: &[usize]) -> (Outcome, Vec<(usize, Vec<u8>)>) {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let h = header();
        let sender = std::thread::spawn(move || {
            let mut sent = 0u64;
            let mut left_out = Vec::new();
            let r = send(
                &mut a,
                &h,
                fake_read,
                || false,
                |told| match told {
                    Told::Bytes(n) => sent += n,
                    Told::File(index, false) => left_out.push(index),
                    _ => {}
                },
                |_| true,
            );
            (r, sent, left_out)
        });
        let got = read_header(&mut b).unwrap();
        assert_eq!(got, header());
        let mut source = StreamSource::accept(b, &got).unwrap();
        let mut taken = Vec::new();
        let mut ok = true;
        for e in virtual_entries(&got).iter().filter(|e| !e.is_dir) {
            let mut s = source.open(e.index).unwrap();
            assert_eq!(s.size, e.size);
            let yes = take.contains(&e.index);
            source.decide(e.index, yes).unwrap();
            if yes {
                let mut data = Vec::new();
                ok &= s.reader.read_to_end(&mut data).is_ok();
                taken.push((e.index, data));
            }
        }
        source.end(ok);
        let (outcome, sent, left_out) = sender.join().unwrap();
        let want: u64 = take.iter().map(|&i| header().items[i].size).sum();
        assert_eq!(sent, want, "only what was said yes to is sent");
        let out: Vec<usize> = [1, 2, 3, 4].into_iter().filter(|i| !take.contains(i)).collect();
        assert_eq!(left_out, out);
        (outcome, taken)
    }

    #[test]
    fn every_file_arrives_whole() {
        let (outcome, taken) = run(&[1, 2, 3, 4]);
        assert_eq!(outcome, Outcome::Done);
        assert_eq!(taken.len(), 4);
        for (index, data) in taken {
            let size = header().items[index].size;
            assert_eq!(data.len() as u64, size);
            assert!(data.iter().enumerate().all(|(k, &v)| v == byte(index, k as u64)));
        }
    }

    #[test]
    fn what_the_import_skips_is_never_sent() {
        // The first and the third are left out (a name conflict, say): the
        // others still arrive whole, and the left out are not even sent.
        let (outcome, taken) = run(&[2, 4]);
        assert_eq!(outcome, Outcome::Done);
        assert_eq!(taken.iter().map(|t| t.0).collect::<Vec<_>>(), vec![2, 4]);
        assert!(taken[1].1.iter().enumerate().all(|(k, &v)| v == byte(4, k as u64)));
        // Everything left out.
        let (outcome, taken) = run(&[]);
        assert_eq!(outcome, Outcome::Done);
        assert!(taken.is_empty());
    }

    #[test]
    fn a_file_left_half_read_does_not_shift_the_next() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let h = header();
        let sender = std::thread::spawn(move || {
            send(&mut a, &h, fake_read, || false, |_| {}, |_| true)
        });
        let got = read_header(&mut b).unwrap();
        let mut source = StreamSource::accept(b, &got).unwrap();
        let mut first = source.open(1).unwrap();
        source.decide(1, true).unwrap();
        let mut some = [0u8; 1000];
        first.reader.read_exact(&mut some).unwrap();
        // The rest of file 1 is thrown away when the next file is decided,
        // and file 2 (not decided about) is left out.
        let mut next = source.open(3).unwrap();
        source.decide(3, true).unwrap();
        let mut data = Vec::new();
        next.reader.read_to_end(&mut data).unwrap();
        assert_eq!(data, (0..5).map(|k| byte(3, k)).collect::<Vec<u8>>());
        // Going back is not possible.
        assert!(source.decide(1, true).is_err());
        let mut rest = source.open(4).unwrap();
        source.decide(4, true).unwrap();
        rest.reader.read_to_end(&mut Vec::new()).unwrap();
        source.end(true);
        assert_eq!(sender.join().unwrap(), Outcome::Done);
    }

    #[test]
    fn a_refusal_stops_the_source_before_anything_is_shown() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let h = header();
        let told = Arc::new(Mutex::new(false));
        let flag = told.clone();
        let sender = std::thread::spawn(move || {
            send(
                &mut a,
                &h,
                fake_read,
                || false,
                move |told| {
                    if matches!(told, Told::Accepted) {
                        *flag.lock().unwrap() = true;
                    }
                },
                |_| true,
            )
        });
        read_header(&mut b).unwrap();
        answer(&mut b, false).unwrap();
        assert_eq!(sender.join().unwrap(), Outcome::Refused);
        // The source is told "accepted" only after a yes.
        assert!(!*told.lock().unwrap());
    }

    #[test]
    fn the_other_side_closing_midway_is_an_end_not_an_error() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let h = header();
        let sender = std::thread::spawn(move || {
            send(&mut a, &h, fake_read, || false, |_| {}, |_| true)
        });
        read_header(&mut b).unwrap();
        answer(&mut b, true).unwrap();
        drop(b);
        assert_eq!(sender.join().unwrap(), Outcome::Ended);
    }

    #[test]
    fn the_source_is_told_only_when_the_first_file_is_decided() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let h = header();
        let told = Arc::new(Mutex::new(false));
        let flag = told.clone();
        let sender = std::thread::spawn(move || {
            send(
                &mut a,
                &h,
                fake_read,
                || true,
                move |told| {
                    if matches!(told, Told::Accepted) {
                        *flag.lock().unwrap() = true;
                    }
                },
                |_| true,
            )
        });
        read_header(&mut b).unwrap();
        answer(&mut b, true).unwrap();
        // The user over there is still deciding (a name conflict, say): the
        // source shows nothing.
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(!*told.lock().unwrap());
        b.write_all(&[1]).unwrap();
        assert_eq!(sender.join().unwrap(), Outcome::Cancelled);
        assert!(*told.lock().unwrap());
    }

    #[test]
    fn the_user_can_cancel_and_a_short_file_is_an_error() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let h = header();
        let t = std::thread::spawn(move || {
            send(&mut a, &h, fake_read, || true, |_| {}, |_| true)
        });
        read_header(&mut b).unwrap();
        answer(&mut b, true).unwrap();
        b.write_all(&[1]).unwrap();
        assert_eq!(t.join().unwrap(), Outcome::Cancelled);

        let (mut a, mut b) = UnixStream::pair().unwrap();
        let h = header();
        let t = std::thread::spawn(move || {
            send(&mut a, &h, |_, _, _| Ok(0), || false, |_| {}, |_| true)
        });
        read_header(&mut b).unwrap();
        answer(&mut b, true).unwrap();
        b.write_all(&[1]).unwrap();
        assert!(matches!(t.join().unwrap(), Outcome::Failed(m) if m.contains("shorter")));
    }

    #[test]
    fn a_stream_that_ends_early_is_an_error_for_the_import() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let h = header();
        let t = std::thread::spawn(move || {
            write_header(&mut a, &h).unwrap();
            let mut ans = [0u8; 1];
            a.read_exact(&mut ans).unwrap();
            // The word about file 1, then a few bytes of it.
            a.read_exact(&mut ans).unwrap();
            a.write_all(&[1, 2, 3]).unwrap();
            // The source goes away in the middle of file 1.
        });
        let got = read_header(&mut b).unwrap();
        let mut source = StreamSource::accept(b, &got).unwrap();
        let mut s = source.open(1).unwrap();
        source.decide(1, true).unwrap();
        t.join().unwrap();
        assert!(s.reader.read_to_end(&mut Vec::new()).is_err());
    }
}

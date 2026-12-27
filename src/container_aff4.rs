//! AFF4 images: a ZIP volume with a `container.description` and an
//! `information.turtle`. The disk is an `aff4:Image` whose data stream is an
//! `aff4:Map` (pieces of other streams, gaps filled by a symbolic stream such
//! as zeros) over an `aff4:ImageStream`: chunks of `aff4:chunkSize` bytes
//! compressed (zlib or deflate, Snappy, LZ4, or not at all), grouped into
//! bevies (zip members `NNNNNNNN` with an index `NNNNNNNN.index`). A plain
//! image stream with no map is read as it is. Encrypted volumes are refused.
//! Evidence images are read-only by design.

use super::imgio::Lru;
use crate::sync_util::unpoisoned;
use super::Container;
use super::Probe;
use super::forensic::{copy_chunks, 
    ChunkCache, ChunkStore, Forensic, MAX_CHUNK, bad, inflate_any, le32, le64, lz4_decode, snappy_decode,
};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::{Arc, Mutex};

#[path = "container_aff4_turtle.rs"]
mod turtle;
#[path = "container_aff4_zip.rs"]
mod zip;

use turtle::{Obj, RDF_TYPE, Triple};
use zip::{Member, Zip};

const NAME: &str = "AFF4";
/// Schemas of the properties: the standard one and the one of the first drafts.
const SCHEMAS: [&str; 2] = ["http://aff4.org/Schema#", "http://afflib.org/2009/aff4#"];
/// A volume's `information.turtle` is at most this large.
const MAX_TURTLE: u64 = 16 << 20;
/// A map or an index is at most this large.
const MAX_TABLE: u64 = 256 << 20;
/// The map of a volume is read in pieces of this size.
const MAP_CHUNK: u64 = 64 * 1024;
/// Bytes of a map entry: map offset, length, target offset, target number.
const MAP_ENTRY: usize = 28;
/// Parsed bevy indexes kept.
const INDEXES: usize = 4;

pub(super) const PROBE: Probe = Probe {
    name: "AFF4",
    extensions: &["aff4"],
    writable: false,
    open,
};

/// The property or type name inside a schema.
fn local(iri: &str) -> &str {
    SCHEMAS.iter().find_map(|s| iri.strip_prefix(s)).unwrap_or(iri)
}

/// A short, safe name for a message: the last part of an IRI.
fn short(iri: &str) -> String {
    let tail = iri.rsplit(['/', '#']).find(|s| !s.is_empty()).unwrap_or("");
    tail.chars().filter(char::is_ascii_graphic).take(24).collect()
}

struct Graph {
    triples: Vec<Triple>,
    /// The triples of each subject, so that a query does not read them all.
    by_subject: HashMap<String, Vec<usize>>,
}

impl Graph {
    fn new(triples: Vec<Triple>) -> Graph {
        let mut by_subject: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, t) in triples.iter().enumerate() {
            by_subject.entry(t.s.clone()).or_default().push(i);
        }
        Graph { triples, by_subject }
    }

    /// The objects of subject `s` and property `p` (a name in the schema).
    fn objects<'a>(&'a self, s: &'a str, p: &'a str) -> impl Iterator<Item = &'a Obj> + 'a {
        self.by_subject
            .get(s)
            .into_iter()
            .flatten()
            .map(|&i| &self.triples[i])
            .filter(move |t| if p == "type" { t.p == RDF_TYPE } else { local(&t.p) == p })
            .map(|t| &t.o)
    }

    fn text<'a>(&'a self, s: &'a str, p: &'a str) -> Option<&'a str> {
        self.objects(s, p)
            .map(|o| match o {
                Obj::Lit(v) | Obj::Iri(v) => v.as_str(),
            })
            .next()
    }

    fn number(&self, s: &str, p: &str) -> Option<u64> {
        self.text(s, p)?.trim().parse().ok()
    }

    fn is_type(&self, s: &str, names: &[&str]) -> bool {
        self.objects(s, "type").any(|o| matches!(o, Obj::Iri(v) if names.contains(&local(v))))
    }

    /// The subjects of these types, in the order the document lists them.
    fn subjects(&self, names: &[&str]) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for t in &self.triples {
            if seen.insert(t.s.as_str()) && self.is_type(&t.s, names) {
                out.push(&t.s);
            }
        }
        out
    }
}

/// How the chunks of an image stream are compressed.
#[derive(Clone, Copy)]
enum Method {
    Zlib,
    /// A chunk as long as a whole chunk was stored as it is (the standard);
    /// the first drafts compressed every chunk.
    Snappy { stored_full: bool },
    Lz4,
    Stored,
}

impl Method {
    fn of(iri: &str) -> io::Result<Method> {
        // The names the writers use: "https://www.ietf.org/rfc/rfc1950.txt",
        // "http://code.google.com/p/snappy/", "https://github.com/google/snappy",
        // "http://code.google.com/p/lz4/", "https://code.google.com/p/lz4/"
        // and "https://github.com/lz4/lz4".
        let tail = iri.trim_end_matches('/').rsplit(['/', '#']).next().unwrap_or("");
        if matches!(tail, "rfc1950.txt" | "rfc1951.txt" | "rfc1950" | "rfc1951") {
            Ok(Method::Zlib)
        } else if tail == "snappy" {
            Ok(Method::Snappy { stored_full: !iri.contains("github") })
        } else if tail == "lz4" {
            Ok(Method::Lz4)
        } else if matches!(local(iri), "compression/stored" | "NullCompressor") {
            Ok(Method::Stored)
        } else {
            Err(bad(NAME, format!("compression method '{}' is not supported", short(iri))))
        }
    }

    fn name(self) -> &'static str {
        match self {
            Method::Zlib => "zlib",
            Method::Snappy { .. } => "snappy",
            Method::Lz4 => "lz4",
            Method::Stored => "stored",
        }
    }
}

/// An image stream: bevies of chunks.
struct ImageStream {
    zip: Arc<Zip>,
    chunk_size: u64,
    per_bevy: u64,
    size: u64,
    method: Method,
    /// How the members of the bevies are named; they are looked up when a
    /// bevy is read (a volume can list millions).
    urn: String,
    volume: String,
    verified: Mutex<Vec<bool>>,
    indexes: Mutex<Lru<Index>>,
    cache: ChunkCache,
}

/// The (offset, length) entries of one bevy index.
type Index = Arc<Vec<(u64, u32)>>;

impl ImageStream {
    fn chunks(&self) -> u64 {
        self.size.div_ceil(self.chunk_size)
    }

    /// The chunks of bevy `b` (the last one may hold fewer).
    fn in_bevy(&self, b: u64) -> u64 {
        self.per_bevy.min(self.chunks().saturating_sub(b * self.per_bevy))
    }

    /// The (offset, length) of every chunk of bevy `b` in its data member.
    fn index(&self, b: u64, data: &Member, member: &Member) -> io::Result<Arc<Vec<(u64, u32)>>> {
        if let Some(index) = unpoisoned(&self.indexes).get(b) {
            return Ok(index.clone());
        }
        let raw = self.zip.read(member, MAX_TABLE)?;
        let n = self.in_bevy(b) as usize;
        let limit = self.chunk_size * 2 + 1024;
        let entries: Vec<(u64, u64)> = if raw.len() % 12 == 0 && raw.len() / 12 >= n {
            raw.chunks_exact(12).take(n).map(|e| (le64(e, 0), le32(e, 8) as u64)).collect()
        } else if raw.len() == 4 * n || (n >= 1 && raw.len() == 4 * (n - 1)) {
            // Offsets only (the drafts): the first chunk starts at 0 when it
            // is not listed, and the last one ends with the bevy.
            let mut starts: Vec<u64> = Vec::with_capacity(n + 1);
            if raw.len() < 4 * n {
                starts.push(0);
            }
            starts.extend(raw.chunks_exact(4).map(|e| le32(e, 0) as u64));
            starts.push(data.size);
            starts.windows(2).take(n).map(|w| (w[0], w[1].saturating_sub(w[0]))).collect()
        } else {
            return Err(bad(NAME, "the bevy index has an unknown size"));
        };
        let mut out: Vec<(u64, u32)> = Vec::with_capacity(entries.len());
        for (off, len) in entries {
            if len == 0 || len > limit || off.checked_add(len).is_none_or(|e| e > data.size) {
                return Err(bad(NAME, "the bevy index is damaged"));
            }
            out.push((off, len as u32));
        }
        if out.len() < n {
            return Err(bad(NAME, "the bevy index is too short"));
        }
        let out = Arc::new(out);
        unpoisoned(&self.indexes).put(b, out.clone());
        Ok(out)
    }

    fn load(&self, idx: u64) -> io::Result<Vec<u8>> {
        let (b, i) = (idx / self.per_bevy, (idx % self.per_bevy) as usize);
        let find = |suffix: String| find_member(&self.zip, &self.volume, &self.urn, &suffix);
        let (data, member) = find(format!("{b:08}"))
            .zip(find(format!("{b:08}.index")))
            .ok_or_else(|| bad(NAME, format!("bevy {b} is missing")))?;
        let (data, member) = (&data, &member);
        // The CRC of the whole bevy is checked the first time it is used; not
        // under the lock, so two readers may check the same one.
        let checked = unpoisoned(&self.verified).get(b as usize).copied().unwrap_or(false);
        if !checked {
            self.zip.verify_stored(data)?;
            if let Some(d) = unpoisoned(&self.verified).get_mut(b as usize) {
                *d = true;
            }
        }
        let index = self.index(b, data, member)?;
        let &(off, len) = index.get(i).ok_or_else(|| bad(NAME, "the bevy index is too short"))?;
        let mut raw = vec![0u8; len as usize];
        self.zip.read_stored(data, off, &mut raw)?;
        let cs = self.chunk_size as usize;
        match self.method {
            Method::Stored => Ok(raw),
            Method::Zlib if raw.len() == cs => Ok(raw),
            Method::Zlib => inflate_any(NAME, &raw, cs),
            Method::Snappy { stored_full: true } | Method::Lz4 if raw.len() == cs => Ok(raw),
            Method::Snappy { .. } => snappy_decode(&raw, cs).map_err(|e| bad(NAME, e)),
            Method::Lz4 => lz4_decode(&raw, cs).map_err(|e| bad(NAME, e)),
        }
    }

    fn chunk(&self, idx: u64) -> io::Result<Arc<Vec<u8>>> {
        self.cache.get(idx, || self.load(idx).map(Arc::new))
    }

    /// Reads `buf.len()` bytes at `off`.
    fn read(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        if off.checked_add(buf.len() as u64).is_none_or(|e| e > self.size) {
            return Err(bad(NAME, "a read lies outside its stream"));
        }
        copy_chunks(NAME, off, buf, self.chunk_size, |i| self.chunk(i))
    }
}

/// A symbolic stream: bytes made up, not stored.
#[derive(Clone, Copy)]
enum Pattern {
    Byte(u8),
    /// A text repeated (in tiles of 1 MiB, as the other readers do).
    Text(&'static [u8]),
}

impl Pattern {
    fn of(iri: &str) -> Option<Pattern> {
        let name = iri
            .strip_prefix("http://afflib.org/2012/SymbolicStream#")
            .map(|h| format!("SymbolicStream{h}"))
            .unwrap_or_else(|| local(iri).to_string());
        match name.as_str() {
            "Zero" => Some(Pattern::Byte(0)),
            "UnknownData" => Some(Pattern::Text(b"UNKNOWN")),
            "UnreadableData" => Some(Pattern::Text(b"UNREADABLEDATA")),
            _ => {
                let hex = name.strip_prefix("SymbolicStream")?;
                (hex.len() == 2).then(|| u8::from_str_radix(hex, 16).ok()).flatten().map(Pattern::Byte)
            }
        }
    }

    fn fill(self, off: u64, buf: &mut [u8]) {
        match self {
            Pattern::Byte(b) => buf.fill(b),
            Pattern::Text(s) => {
                for (i, x) in buf.iter_mut().enumerate() {
                    *x = s[(((off + i as u64) % (1 << 20)) % s.len() as u64) as usize];
                }
            }
        }
    }
}

/// Targets of one map; real ones have a handful.
const MAX_TARGETS: usize = 1 << 16;
/// The list of a map's targets: one short line each.
const MAX_TARGET_LIST: u64 = 8 << 20;

/// A stored zip member used as a stream (an image that was not compressed).
struct Segment {
    zip: Arc<Zip>,
    member: Member,
    verified: Mutex<bool>,
}

impl Segment {
    fn read(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        // Not under the lock: the member can be the whole disk, and two
        // readers may well check it at once.
        if !*unpoisoned(&self.verified) {
            self.zip.verify_stored(&self.member)?;
            *unpoisoned(&self.verified) = true;
        }
        self.zip.read_stored(&self.member, off, buf)
    }
}

enum Target {
    Stream(Arc<ImageStream>),
    Segment(Segment),
    Pattern(Pattern),
}

struct MapEntry {
    start: u64,
    len: u64,
    target_off: u64,
    target: u32,
}

/// An `aff4:Map`: ranges of the disk that come from other streams.
struct MapStream {
    entries: Vec<MapEntry>,
    targets: Vec<Target>,
    gap: Pattern,
}

impl MapStream {
    fn read(&self, start: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = start + buf.len() as u64;
        let mut pos = start;
        let mut i = self.entries.partition_point(|e| e.start + e.len <= start);
        while pos < end {
            let part = |from: u64, to: u64| (from - start) as usize..(to - start) as usize;
            match self.entries.get(i) {
                Some(e) if e.start <= pos => {
                    let to = end.min(e.start + e.len);
                    let at = e.target_off + (pos - e.start);
                    let dst = &mut buf[part(pos, to)];
                    match self.targets.get(e.target as usize) {
                        Some(Target::Stream(s)) => s.read(at, dst)?,
                        Some(Target::Segment(s)) => s.read(at, dst)?,
                        Some(Target::Pattern(p)) => p.fill(at, dst),
                        None => return Err(bad(NAME, "a map points to a missing stream")),
                    }
                    pos = to;
                    i += 1;
                }
                next => {
                    let to = next.map_or(end, |e| end.min(e.start));
                    self.gap.fill(pos, &mut buf[part(pos, to)]);
                    pos = to;
                }
            }
        }
        Ok(())
    }
}

enum Root {
    Direct(Arc<ImageStream>),
    Map(MapStream),
}

/// The disk of an AFF4 volume.
struct Aff4 {
    root: Root,
    size: u64,
    chunk_size: u64,
    label: String,
}

impl ChunkStore for Aff4 {
    fn name(&self) -> &'static str {
        NAME
    }

    fn variant(&self) -> String {
        self.label.clone()
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn chunk_size(&self) -> u64 {
        self.chunk_size
    }

    fn load(&self, index: u64) -> io::Result<Arc<Vec<u8>>> {
        match &self.root {
            Root::Direct(s) => s.chunk(index),
            Root::Map(m) => {
                let start = index * self.chunk_size;
                let mut v = vec![0u8; self.chunk_size.min(self.size.saturating_sub(start)) as usize];
                m.read(start, &mut v)?;
                Ok(Arc::new(v))
            }
        }
    }
}

/// The zip member `suffix` of stream `urn`, named by its full URN or relative
/// to the volume `volume`.
fn find_member(zip: &Zip, volume: &str, urn: &str, suffix: &str) -> Option<Member> {
    zip.get(&format!("{urn}/{suffix}")).or_else(|| {
        let rel = urn.strip_prefix(volume)?.strip_prefix('/')?;
        zip.get(&format!("{rel}/{suffix}"))
    })
}

/// What is needed to find the streams of a volume.
struct Volume {
    zip: Arc<Zip>,
    graph: Graph,
    volume: String,
    streams: HashMap<String, Arc<ImageStream>>,
}

impl Volume {
    /// The zip member `suffix` of stream `urn`, named by its full URN or
    /// relative to the volume.
    fn member(&self, urn: &str, suffix: &str) -> Option<Member> {
        find_member(&self.zip, &self.volume, urn, suffix)
    }

    /// A zip member that is a stream by itself, named by its URN.
    fn segment(&self, urn: &str) -> Option<Member> {
        self.zip.get(urn).or_else(|| {
            let rel = urn.strip_prefix(self.volume.as_str())?.strip_prefix('/')?;
            self.zip.get(rel)
        })
    }

    fn image_stream(&mut self, urn: &str) -> io::Result<Arc<ImageStream>> {
        if let Some(s) = self.streams.get(urn) {
            return Ok(s.clone());
        }
        let g = &self.graph;
        let size = g.number(urn, "size").ok_or_else(|| bad(NAME, "an image stream has no size"))?;
        let chunk_size = g.number(urn, "chunkSize").unwrap_or(32768);
        let per_bevy = g.number(urn, "chunksInSegment").unwrap_or(1024);
        let method = match g.text(urn, "compressionMethod") {
            Some(m) => Method::of(m)?,
            None => Method::Zlib,
        };
        if chunk_size == 0 || chunk_size > MAX_CHUNK || per_bevy == 0 || per_bevy > 1 << 24 {
            return Err(bad(NAME, "the chunk geometry is invalid"));
        }
        let chunks = size.div_ceil(chunk_size);
        let bevies_n = chunks.div_ceil(per_bevy);
        if bevies_n > self.zip.count() as u64 {
            return Err(bad(NAME, "the stream has more bevies than the volume has members"));
        }
        let s = Arc::new(ImageStream {
            zip: self.zip.clone(),
            chunk_size,
            per_bevy,
            size,
            method,
            urn: urn.to_string(),
            volume: self.volume.clone(),
            verified: Mutex::new(vec![false; bevies_n as usize]),
            indexes: Mutex::new(Lru::new(INDEXES)),
            cache: ChunkCache::new(),
        });
        self.streams.insert(urn.to_string(), s.clone());
        Ok(s)
    }

    fn map(&mut self, urn: &str, size: u64) -> io::Result<(MapStream, u64)> {
        let g = &self.graph;
        let gap = match g.text(urn, "mapGapDefaultStream") {
            Some(iri) => Pattern::of(iri).ok_or_else(|| bad(NAME, "the map gap stream is not supported"))?,
            None => Pattern::Byte(0),
        };
        let (map, idx) = self.member(urn, "map").zip(self.member(urn, "idx")).ok_or_else(|| bad(NAME, "a map has no map or idx member"))?;
        let idx_text = String::from_utf8_lossy(&self.zip.read(&idx, MAX_TARGET_LIST)?).into_owned();
        let mut targets = Vec::new();
        for line in idx_text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if targets.len() >= MAX_TARGETS {
                return Err(bad(NAME, "the map has too many targets"));
            }
            targets.push(match Pattern::of(line) {
                Some(p) => Target::Pattern(p),
                None if self.graph.is_type(line, &["ImageStream", "stream", "image"]) => {
                    Target::Stream(self.image_stream(line)?)
                }
                None if self.graph.is_type(line, &["zip_segment", "ZipSegment"]) => {
                    let member = self.segment(line).ok_or_else(|| bad(NAME, "a map points to a missing zip member"))?;
                    Target::Segment(Segment {
                        zip: self.zip.clone(),
                        member,
                        verified: Mutex::new(false),
                    })
                }
                None => return Err(bad(NAME, "a map points to a stream of an unsupported kind")),
            });
        }
        if map.size > MAX_TABLE {
            return Err(bad(NAME, "the map is too large"));
        }
        if map.size % MAP_ENTRY as u64 != 0 {
            return Err(bad(NAME, "the map has a partial entry"));
        }
        let mut entries: Vec<MapEntry> = Vec::with_capacity((map.size / MAP_ENTRY as u64).min(1 << 16) as usize);
        let mut end = 0u64;
        // in pieces: the whole map and its entries would be twice the memory
        self.zip.read_records(&map, MAX_TABLE, MAP_ENTRY, &mut |raw| {
            for e in raw.chunks_exact(MAP_ENTRY) {
                let (start, len, target_off, target) = (le64(e, 0), le64(e, 8), le64(e, 16), le32(e, 24));
                let stop = start.checked_add(len);
                let reach = target_off.checked_add(len);
                let ok = len > 0 && start >= end && stop.is_some() && reach.is_some();
                let inside = match targets.get(target as usize) {
                    Some(Target::Stream(s)) => reach.is_some_and(|r| r <= s.size),
                    Some(Target::Segment(s)) => reach.is_some_and(|r| r <= s.member.size),
                    Some(Target::Pattern(_)) => true,
                    None => false,
                };
                if !ok || !inside {
                    return Err(bad(NAME, "the map is damaged"));
                }
                end = start + len;
                entries.push(MapEntry { start, len, target_off, target });
            }
            Ok(())
        })?;
        let size = if size > 0 { size } else { end };
        Ok((MapStream { entries, targets, gap }, size))
    }
}

fn open(path: &Path, _write: bool) -> io::Result<Option<Box<dyn Container>>> {
    if !path.is_file() {
        return Ok(None);
    }
    let file = File::open(path)?;
    let mut sig = [0u8; 4];
    if (&file).read_exact(&mut sig).is_err() || &sig != b"PK\x03\x04" {
        return Ok(None);
    }
    let named = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("aff4"));
    let zip = match Zip::open(file) {
        Ok(z) => Arc::new(z),
        // Another kind of zip is no business of ours.
        Err(_) if !named => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some(description) = zip.get("container.description") else {
        return Ok(None);
    };
    let volume = String::from_utf8_lossy(&zip.read(&description, 4096)?).trim().to_string();
    let turtle = zip
        .get("information.turtle")
        .ok_or_else(|| bad(NAME, "the volume has no information.turtle"))?;
    let text = String::from_utf8_lossy(&zip.read(&turtle, MAX_TURTLE)?).into_owned();
    let triples = turtle::parse(&text).map_err(|e| bad(NAME, e))?;
    let mut vol = Volume {
        zip,
        graph: Graph::new(triples),
        volume,
        streams: HashMap::new(),
    };
    build(&mut vol).map(Some)
}

/// Finds the disk of the volume and its streams.
fn build(vol: &mut Volume) -> io::Result<Box<dyn Container>> {
    let g = &vol.graph;
    if !g.subjects(&["EncryptedStream"]).is_empty()
        || g.triples.iter().any(|t| matches!(local(&t.p), "keyBag" | "wrappedKey"))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "AFF4 encryption is not supported",
        ));
    }
    let images: Vec<(String, String)> = g
        .subjects(&["Image", "DiskImage", "ContiguousImage"])
        .into_iter()
        .filter_map(|i| Some((i.to_string(), g.text(i, "dataStream")?.to_string())))
        .collect();
    let (image, data) = if let Some((i, d)) = images.first() {
        (Some(i.clone()), d.clone())
    } else {
        // No image object: a map or a stream of the volume is the disk.
        let pick = g
            .subjects(&["Map", "map"])
            .into_iter()
            .next()
            .or_else(|| g.subjects(&["ImageStream", "stream", "image"]).into_iter().next());
        match pick {
            Some(s) => (None, s.to_string()),
            None => return Err(bad(NAME, "the volume holds no disk image")),
        }
    };
    let image_size = image.and_then(|i| g.number(&i, "size"));
    // The same ceiling as the other formats: a size from a text file is not
    // to be trusted with scans of that length.
    let sized = |size: u64| {
        if size == 0 || size > 1 << 50 { Err(bad(NAME, "the image size is invalid")) } else { Ok(size) }
    };
    let more = if images.len() > 1 { ", first of several images" } else { "" };
    if vol.graph.is_type(&data, &["Map", "map"]) {
        let map_size = vol.graph.number(&data, "size").or(image_size).unwrap_or(0);
        let (map, size) = vol.map(&data, map_size)?;
        let size = sized(size)?;
        let packing = vol.streams.values().next().map_or("no data", |s| s.method.name());
        return Ok(Forensic::boxed(Aff4 {
            root: Root::Map(map),
            size,
            chunk_size: MAP_CHUNK,
            label: format!("AFF4 ({packing}, with a map{more})"),
        }));
    }
    if vol.graph.is_type(&data, &["ImageStream", "stream", "image"]) {
        let s = vol.image_stream(&data)?;
        return Ok(Forensic::boxed(Aff4 {
            size: sized(s.size)?,
            chunk_size: s.chunk_size,
            label: format!("AFF4 ({}{more})", s.method.name()),
            root: Root::Direct(s),
        }));
    }
    Err(bad(NAME, "the disk of the volume is a stream of an unsupported kind"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbolic_streams() {
        let p = |s: &str| Pattern::of(s);
        assert!(matches!(p("http://aff4.org/Schema#Zero"), Some(Pattern::Byte(0))));
        assert!(matches!(p("http://aff4.org/Schema#SymbolicStreamFF"), Some(Pattern::Byte(0xff))));
        assert!(matches!(p("http://aff4.org/Schema#SymbolicStream61"), Some(Pattern::Byte(0x61))));
        assert!(matches!(p("http://afflib.org/2012/SymbolicStream#0a"), Some(Pattern::Byte(10))));
        assert!(p("http://aff4.org/Schema#NoData").is_none());
        assert!(p("aff4://some-stream").is_none());
        let mut b = [0u8; 20];
        Pattern::Text(b"UNKNOWN").fill(5, &mut b);
        assert_eq!(&b[..4], b"WNUN");
        // The text restarts with every tile of 1 MiB.
        Pattern::Text(b"UNKNOWN").fill((1 << 20) - 2, &mut b);
        assert_eq!(&b[..4], b"KNUN");
    }

    #[test]
    fn compression_methods() {
        assert!(matches!(Method::of("http://code.google.com/p/snappy/"), Ok(Method::Snappy { stored_full: true })));
        assert!(matches!(Method::of("https://github.com/google/snappy"), Ok(Method::Snappy { stored_full: false })));
        assert!(matches!(Method::of("https://www.ietf.org/rfc/rfc1950.txt"), Ok(Method::Zlib)));
        assert!(matches!(Method::of("https://tools.ietf.org/html/rfc1951"), Ok(Method::Zlib)));
        assert!(matches!(Method::of("https://code.google.com/p/lz4/"), Ok(Method::Lz4)));
        assert!(matches!(Method::of("http://aff4.org/Schema#NullCompressor"), Ok(Method::Stored)));
        let e = Method::of("http://example.org/bz2 \u{1}").err().unwrap().to_string();
        assert!(e.contains("AFF4") && e.contains("bz2"), "{e}");
    }
}

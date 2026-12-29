//! Optional on-disk index for trees too large to scan live.
//!
//! It stores which files contain which terms, and nothing else. Results are always scored from the files themselves,
//! so a stale index can miss a new file but can never show old text. A full build spills sorted runs and merges them
//! once. A refresh writes one small delta file against the untouched base.
use crate::defs::each_defined_name;
use crate::files::{self, read_text};
use crate::search::{path_terms, path_weight};
use crate::text::{Term, each_term, stem};
use memmap2::Mmap;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

// Also changes when the rules for which files are read change, because a refresh skips files that look unchanged.
const MAGIC: u64 = u64::from_le_bytes(*b"PAWGREP6");
const SLOTS: usize = 14;
const HEADER: usize = SLOTS * 8;
const ID_BITS: u32 = 24;
const BLOCK: u64 = 128;
const PATH_BLOCK: usize = 64;
/// Below this many files a live scan is fast enough and always current.
const LIVE_MAX_FILES: u32 = 20_000;
/// Postings each worker holds before it spills a sorted run, 8 bytes each.
const RUN_POSTINGS: usize = 9 << 17;
/// Words of one file to collect before repeats are dropped.
const MAX_PENDING: usize = 1 << 17;
const LARGE_FILE: u64 = 1 << 20;

fn hash(namespace: u8, term: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    // The namespace is hashed like a letter of its own, so it cannot cancel out against the first real one.
    for b in std::iter::once(namespace).chain(term.bytes()) {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h ^= h >> 32;
    h = h.wrapping_mul(0xd6e8_feb8_6659_fd93);
    h >> ID_BITS
}

const CONTENT: u8 = 0;
const PATH: u8 = 1;
/// Words of the file name alone. Without them, a file named after its directory looks like all its neighbours.
const NAME: u8 = 3;
/// Words of the names a file defines, so that its users cannot crowd out the one file that matters.
const DEFINED: u8 = 4;
/// Added to a namespace for whole compound words. `userId` must not answer a search for `userid`.
const WHOLE: u8 = 8;

fn key(namespace: u8, term: &str, compound: bool) -> u64 {
    hash(namespace + if compound { WHOLE } else { 0 }, term)
}

fn put(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn take(b: &mut &[u8]) -> Option<u64> {
    let (mut v, mut shift) = (0u64, 0);
    loop {
        let (&c, rest) = b.split_first()?;
        *b = rest;
        v |= u64::from(c & 0x7f) << shift;
        if c < 0x80 {
            return Some(v);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Meta {
    ctime: u64,
    size: u32,
}

struct Segment {
    map: Mmap,
    h: [u64; SLOTS],
}

// Header slots.
const CREATED: usize = 1;
const FILES: usize = 2;
const ROOT: usize = 3;
const PATHS: usize = 4;
const OFFSETS: usize = 5;
const METAS: usize = 6;
const POSTINGS: usize = 7;
const SPARSE: usize = 8;
const TOMBS: usize = 9;
const END: usize = 10;
/// Identity of a base, or of the base a delta belongs to.
const BASE: usize = 11;
/// Searchable files and their total size, for the mean length that ranking needs.
const TEXT_FILES: usize = 12;
const TEXT_BYTES: usize = 13;

impl Segment {
    fn open(path: &Path, root: &Path) -> Option<Self> {
        let f = File::open(path).ok()?;
        // SAFETY: segments are written to a temporary file, renamed into place and never modified afterwards.
        let map = unsafe { Mmap::map(&f) }.ok()?;
        let mut h = [0u64; SLOTS];
        for (i, v) in h.iter_mut().enumerate() {
            *v = u64::from_le_bytes(map.get(i * 8..i * 8 + 8)?.try_into().ok()?);
        }
        let s = Self { map, h };
        let ordered = h[0] == MAGIC && h[ROOT] == HEADER as u64 && h[ROOT..=END].windows(2).all(|w| w[0] <= w[1]);
        // Only subtract section offsets once they are known to be in order.
        let sized = ordered
            && h[END] == s.map.len() as u64
            && h[FILES] < 1 << ID_BITS
            && h[METAS] - h[OFFSETS] >= h[FILES].div_ceil(PATH_BLOCK as u64) * 4
            && h[POSTINGS] - h[METAS] >= h[FILES] * 16;
        (sized && s.section(ROOT) == root.as_os_str().as_encoded_bytes()).then_some(s)
    }

    fn section(&self, i: usize) -> &[u8] {
        &self.map[self.h[i] as usize..self.h[i + 1] as usize]
    }

    fn len(&self) -> u32 {
        self.h[FILES] as u32
    }

    fn u32_at(&self, section: usize, i: usize) -> u32 {
        let at = self.h[section] as usize + i * 4;
        self.map.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn paths_from(&self, id: u32) -> (&[u8], Vec<u8>) {
        let start = self.u32_at(OFFSETS, id as usize / PATH_BLOCK) as usize;
        let mut input = self.section(PATHS).get(start..).unwrap_or_default();
        let mut path = Vec::new();
        for _ in 0..id as usize % PATH_BLOCK {
            if read_path(&mut input, &mut path).is_none() {
                return (&[], Vec::new());
            }
        }
        (input, path)
    }

    fn path(&self, id: u32) -> Vec<u8> {
        let (mut input, mut path) = self.paths_from(id);
        if read_path(&mut input, &mut path).is_none() {
            path.clear();
        }
        path
    }

    fn weight(&self, id: u32) -> f32 {
        f32::from_bits(self.u32_at(METAS, id as usize * 4 + 3))
    }

    fn meta(&self, id: u32) -> Meta {
        let at = id as usize * 4;
        let ctime = u64::from(self.u32_at(METAS, at)) | u64::from(self.u32_at(METAS, at + 1)) << 32;
        Meta { ctime, size: self.u32_at(METAS, at + 2) }
    }

    /// Ids of files under `prefix`. Ids follow path order, so a directory is one contiguous range.
    fn range(&self, prefix: &[u8]) -> (u32, u32) {
        if prefix.is_empty() {
            return (0, self.len());
        }
        let find = |past: &dyn Fn(&[u8]) -> bool| {
            let (mut lo, mut hi) = (0, self.len());
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if past(&self.path(mid)) { hi = mid } else { lo = mid + 1 }
            }
            lo
        };
        let start = find(&|p| p >= prefix);
        (start, find(&|p| p >= prefix && !p.starts_with(prefix)).max(start))
    }

    fn tombs(&self) -> Vec<u32> {
        self.section(TOMBS).as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect()
    }

    /// File ids for a term in the requested range, in ascending order.
    fn postings(&self, term: u64, range: (u32, u32)) -> Vec<u32> {
        self.find(term, range).unwrap_or_default()
    }

    fn find(&self, term: u64, (start, end): (u32, u32)) -> Option<Vec<u32>> {
        let sparse = self.section(SPARSE);
        let entry = |i: usize| -> Option<(u64, u64)> {
            let b = sparse.get(i * 16..i * 16 + 16)?;
            Some((u64::from_le_bytes(b[..8].try_into().ok()?), u64::from_le_bytes(b[8..].try_into().ok()?)))
        };
        let (mut lo, mut hi) = (0, sparse.len() / 16);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if entry(mid)?.0 <= term { lo = mid + 1 } else { hi = mid }
        }
        let mut b = self.section(POSTINGS).get(entry(lo.checked_sub(1)?)?.1 as usize..)?;
        let mut h = 0u64;
        for _ in 0..BLOCK {
            let head = take(&mut b)?;
            h = h.checked_add(head >> 3)?;
            let bytes = match head & 7 {
                0 => usize::try_from(take(&mut b)?).ok()?,
                tag => tag as usize + 2,
            };
            if h == term {
                let mut list = b.get(..bytes)?;
                let mut id = u32::try_from(take(&mut list)?).ok()?;
                if id >= self.len() {
                    return None;
                }
                let mut ids = Vec::new();
                let mut bits = Bits::default();
                while id < end {
                    if id >= start {
                        ids.push(id);
                    }
                    if bits.len < 64 {
                        bits.fill(&mut list);
                    }
                    if bits.word == 0 && list.is_empty() && bits.len < 8 {
                        return Some(ids);
                    }
                    // Each gap of one takes one bit. Directory names often match entire blocks.
                    if bits.word & 0xff == 0xff {
                        let run = (bits.word as u64).trailing_ones();
                        ids.extend((id + 1).max(start)..(id + run).min(end));
                        bits.word >>= run;
                        bits.len -= run;
                        id += run;
                    } else {
                        id = id.checked_add(bits.pop(ID_BITS)? as u32)?;
                    }
                    if id >= self.len() {
                        return None;
                    }
                }
                return Some(ids);
            }
            if h > term {
                return None;
            }
            b = b.get(bytes..)?;
        }
        None
    }
}

#[derive(Default)]
struct Listed {
    paths: Vec<u8>,
    offsets: Vec<usize>,
    files: Vec<Meta>,
}

impl Listed {
    fn push(&mut self, prev: &[u8], path: &[u8], meta: Meta) {
        if self.files.len().is_multiple_of(PATH_BLOCK) {
            self.offsets.push(self.paths.len());
            put_path(&mut self.paths, &[], path);
        } else {
            put_path(&mut self.paths, prev, path);
        }
        self.files.push(meta);
    }
}

fn put_path(out: &mut Vec<u8>, prev: &[u8], path: &[u8]) {
    let shared = prev.iter().zip(path).take_while(|(a, b)| a == b).count();
    put(out, shared as u64);
    put(out, (path.len() - shared) as u64);
    out.extend_from_slice(&path[shared..]);
}

fn read_path(input: &mut &[u8], path: &mut Vec<u8>) -> Option<()> {
    let shared = usize::try_from(take(input)?).ok()?;
    let len = usize::try_from(take(input)?).ok()?;
    if shared > path.len() {
        return None;
    }
    path.truncate(shared);
    path.extend_from_slice(input.get(..len)?);
    *input = input.get(len..)?;
    Some(())
}

fn too_many() -> io::Error {
    io::Error::other("too many files for one index, index a subdirectory instead")
}

// Sort short batches so the walk never holds a full copy of every directory name.
#[derive(Default)]
struct Batch {
    pending: Vec<(PathBuf, Meta)>,
    sorted: Listed,
    incomplete: bool,
}

impl Batch {
    fn finish(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.pending.sort_unstable_by(|a, b| a.0.as_os_str().cmp(b.0.as_os_str()));

        let mut prev = PathBuf::new();
        for (path, meta) in self.pending.drain(..) {
            self.sorted.push(prev.as_os_str().as_encoded_bytes(), path.as_os_str().as_encoded_bytes(), meta);
            prev = path;
        }
    }
}

/// Each worker sorts batches of paths as it walks the tree.
fn list(root: &Path) -> io::Result<(Vec<Listed>, bool)> {
    let (batches, mut incomplete) = files::walk(root, files::threads(), None, Batch::default, |batch, p| {
        let Ok(rel) = p.strip_prefix(root) else { return };
        let m = match p.symlink_metadata() {
            Ok(m) => m,
            Err(e) => {
                batch.incomplete |= files::incomplete_walk(&e);
                return;
            }
        };
        // The change time also moves when a tool restores an old modification time.
        let ctime = (m.ctime() as u64).wrapping_mul(1_000_000_000).wrapping_add(m.ctime_nsec() as u64);
        batch.pending.push((rel.to_owned(), Meta { ctime, size: m.size().min(u64::from(u32::MAX)) as u32 }));
        if batch.pending.len() == RUN_FILES {
            batch.finish();
        }
    });
    let parts: Vec<_> = batches
        .into_iter()
        .map(|mut batch| {
            incomplete |= batch.incomplete;
            batch.finish();
            batch.sorted
        })
        .collect();
    let n: usize = parts.iter().map(|p| p.files.len()).sum();
    if n >= 1 << ID_BITS {
        return Err(too_many());
    }
    Ok((parts, incomplete))
}

/// Merge the sorted batches in byte order so a directory occupies one range of ids.
fn sorted(parts: &[Listed], mut visit: impl FnMut(&[u8], Meta) -> io::Result<()>) -> io::Result<()> {
    let mut pending = BinaryHeap::new();
    let mut streams = Vec::new();
    for part in parts {
        for (i, files) in part.files.chunks(RUN_FILES).enumerate() {
            let start = part.offsets[i * (RUN_FILES / PATH_BLOCK)];
            let mut input = &part.paths[start..];
            let mut path = Vec::new();
            read_path(&mut input, &mut path).unwrap();
            pending.push(Reverse((path, streams.len())));
            streams.push((input, files.iter()));
        }
    }
    while let Some(mut item) = pending.peek_mut() {
        let Reverse((path, i)) = &mut *item;
        let (input, files) = &mut streams[*i];
        visit(path, *files.next().unwrap())?;
        if files.len() == 0 {
            std::collections::binary_heap::PeekMut::pop(item);
        } else {
            read_path(input, path).unwrap();
        }
    }
    Ok(())
}

struct Counted<W> {
    inner: W,
    n: u64,
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(b)?;
        self.n += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

// Elias delta codes, low bits first. A gap of one takes one bit.
// Each value encodes the bit length, then the value without its leading one.
#[derive(Default)]
struct Bits {
    word: u128,
    len: u32,
}

impl Bits {
    fn push(&mut self, value: u64, out: &mut Vec<u8>) {
        let n = value.ilog2();
        let k = (n + 1).ilog2();
        let code = (1u64 << k) | (u64::from(n + 1 - (1 << k)) << (k + 1)) | ((value ^ (1 << n)) << (2 * k + 1));
        self.append(code, n + 2 * k + 1, out);
    }

    fn append(&mut self, code: u64, width: u32, out: &mut Vec<u8>) {
        self.word |= u128::from(code) << self.len;
        self.len += width;
        if self.len >= 64 {
            out.extend_from_slice(&(self.word as u64).to_le_bytes());
            self.len -= 64;
            self.word >>= 64;
        }
    }

    // A file gap fits in 13 bits. Jumps between hashes cluster near 36 bits.
    // Four low zeros are unused by small delta codes and introduce a wide jump.
    fn push_run(&mut self, gap: u64, out: &mut Vec<u8>) {
        if gap < 1 << 15 {
            return self.push(gap, out);
        }
        let tag = match gap.ilog2() {
            0..=35 => 0,
            36 => 1,
            37..=38 => 2,
            _ => 3,
        };
        self.append(gap << 6 | (tag as u64) << 4, 6 + JUMP_BITS[tag], out);
    }

    fn pop_run(&mut self) -> Option<u64> {
        if self.word & 15 != 0 {
            return self.pop(15);
        }
        let n = JUMP_BITS[(self.word as usize >> 4) & 3];
        let value = (self.word as u64 >> 6) & ((1 << n) - 1);
        self.len = self.len.checked_sub(n + 6)?;
        self.word >>= n + 6;
        Some(value)
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.word.to_le_bytes()[..self.len.div_ceil(8) as usize]);
        *self = Self::default();
    }

    fn pop(&mut self, max_bits: u32) -> Option<u64> {
        let word = self.word as u64;
        let k = word.trailing_zeros();
        if k > 5 {
            return None;
        }
        let n = (1 << k) - 1 + ((word >> (k + 1)) as u32 & ((1 << k) - 1));
        let width = n + 2 * k + 1;
        if n >= max_bits || width > self.len {
            return None;
        }
        self.word >>= width;
        self.len -= width;
        Some((1 << n) | ((word >> (2 * k + 1)) & ((1 << n) - 1)))
    }

    fn fill(&mut self, b: &mut &[u8]) {
        let mut bytes = [0; 8];
        let n = b.len().min(8);
        bytes[..n].copy_from_slice(&b[..n]);
        *b = &b[n..];
        self.word |= u128::from(u64::from_le_bytes(bytes)) << self.len;
        self.len += n as u32 * 8;
    }
}

// Runs cover disjoint file ranges. Store only the low bits of each id in the run.
const RUN_BITS: u32 = 13;
const JUMP_BITS: [u32; 4] = [36, 37, 39, 40 + RUN_BITS + 1];
const RUN_FILES: usize = 1 << RUN_BITS;

struct Run {
    input: Box<dyn io::BufRead + Send>,
    last: u64,
    remaining: usize,
    bits: Bits,
    base: u64,
}

impl Run {
    fn next(&mut self) -> io::Result<Option<u64>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        while self.bits.len < 64 {
            let b = self.input.fill_buf()?;
            if b.is_empty() {
                break;
            }
            let mut input = b;
            self.bits.fill(&mut input);
            let n = b.len() - input.len();
            self.input.consume(n);
        }
        let gap = self.bits.pop_run().ok_or(io::ErrorKind::UnexpectedEof)?;
        self.last += gap;
        self.remaining -= 1;
        let v = self.last - 1;
        Ok(Some((v >> RUN_BITS) << ID_BITS | (self.base + (v & (RUN_FILES as u64 - 1)))))
    }
}

fn spill(dir: &Path, buf: &mut Vec<u64>, base: usize, written: &AtomicU64, budget: &mut usize) -> io::Result<Run> {
    buf.sort_unstable();
    let mut enc = Vec::new();
    let mut bits = Bits::default();
    let mut last = 0;
    let mut file = None;
    let mut chunks = buf.chunks(8192);
    while let Some(chunk) = chunks.next() {
        for &v in chunk {
            bits.push_run(v + 1 - last, &mut enc);
            last = v + 1;
        }
        if chunks.len() == 0 {
            bits.finish(&mut enc);
        }
        if file.is_none() && enc.len() > *budget {
            let path = dir.join(format!("run-{base}.tmp"));
            file = Some(File::options().create_new(true).read(true).write(true).open(&path)?);
            fs::remove_file(path)?;
        }
        if let Some(f) = &mut file
            && (enc.len() >= 65536 || chunks.len() == 0)
        {
            f.write_all(&enc)?;
            enc.clear();
        }
    }
    let input: Box<dyn io::BufRead + Send> = if let Some(mut f) = file {
        written.fetch_add(f.metadata()?.len(), Ordering::Relaxed);
        io::Seek::rewind(&mut f)?;
        Box::new(BufReader::new(f))
    } else {
        *budget -= enc.len();
        Box::new(io::Cursor::new(enc.into_boxed_slice()))
    };
    let remaining = buf.len();
    buf.clear();
    Ok(Run { input, last: 0, remaining, bits, base: base as u64 })
}

/// Write a segment, and return the bytes written, temporary runs included.
fn write_segment(root: &Path, dir: &Path, name: &str, parts: Vec<Listed>, tombs: &[u32], base: u64) -> io::Result<u64> {
    let n: usize = parts.iter().map(|p| p.files.len()).sum();
    let tmp = dir.join(format!("{name}.tmp"));
    let mut w = Counted {
        inner: BufWriter::with_capacity(1 << 20, File::options().create_new(true).read(true).write(true).open(&tmp)?),
        n: 0,
    };
    let mut h = [0u64; SLOTS];
    w.write_all(&[0; HEADER])?;
    h[0] = MAGIC;
    h[CREATED] = now();
    h[FILES] = n as u64;
    h[ROOT] = w.n;
    w.write_all(root.as_os_str().as_encoded_bytes())?;
    h[PATHS] = w.n;

    let mut files = Vec::with_capacity(n);
    let mut offsets = Vec::with_capacity(n.div_ceil(PATH_BLOCK) + 1);
    let mut enc = Vec::new();
    let mut prev = Vec::new();
    sorted(&parts, |path, f| {
        if files.len().is_multiple_of(PATH_BLOCK) {
            offsets.push(u32::try_from(w.n - h[PATHS]).map_err(|_| too_many())?);
            prev.clear();
        }
        enc.clear();
        put_path(&mut enc, &prev, path);
        w.write_all(&enc)?;
        files.push(f);
        prev.clear();
        prev.extend_from_slice(path);
        Ok(())
    })?;
    drop(parts);
    h[OFFSETS] = w.n;
    for offset in &offsets {
        w.write_all(&offset.to_le_bytes())?;
    }
    offsets.push(u32::try_from(h[OFFSETS] - h[PATHS]).map_err(|_| too_many())?);
    h[METAS] = w.n;
    w.flush()?;
    // Workers read only their own range of the path table, so the walk can release its copy.
    let file = w.inner.get_ref();
    let (next, written) = (AtomicU32::new(0), AtomicU64::new(0));
    let weights: Vec<_> = (0..n).map(|_| AtomicU32::new(0)).collect();
    let turn = Mutex::new(());
    let workers = files::threads().min(n.div_ceil(RUN_FILES));
    let work = || -> io::Result<Vec<Run>> {
        // Leave room for the file table, eight 9 MiB posting buffers and a large source file.
        let mut budget = (48usize << 20).saturating_sub(n * (size_of::<Meta>() + size_of::<AtomicU32>())) / workers;
        let mut runs = Vec::new();
        let mut paths = Vec::new();
        let mut post = Vec::with_capacity(RUN_POSTINGS.min(n * 256 + 1024));
        let (mut buf, mut scratch, mut terms, mut rel) = (Vec::new(), String::new(), Vec::<u64>::new(), Vec::new());
        loop {
            let from = next.fetch_add(RUN_FILES as u32, Ordering::Relaxed) as usize;
            if from >= n {
                return Ok(runs);
            }
            let start = offsets[from / PATH_BLOCK];
            let end = offsets[(from + RUN_FILES).min(n).div_ceil(PATH_BLOCK)];
            paths.resize((end - start) as usize, 0);
            file.read_exact_at(&mut paths, h[PATHS] + u64::from(start))?;
            let mut input = paths.as_slice();
            let mut base = from;
            if post.capacity() > RUN_POSTINGS {
                post = Vec::with_capacity(RUN_POSTINGS);
            }
            for (id, weight) in weights.iter().enumerate().take(from + RUN_FILES).skip(from) {
                read_path(&mut input, &mut rel).ok_or(io::ErrorKind::InvalidData)?;
                let name = std::ffi::OsStr::from_bytes(&rel);
                let path = root.join(name);
                // Workers take turns with large files, so their buffers do not add up.
                let large = path.symlink_metadata().is_ok_and(|m| m.size() > LARGE_FILE);
                let _turn = large.then(|| turn.lock().unwrap_or_else(PoisonError::into_inner));
                if !read_text(&path, &mut buf) {
                    continue;
                }
                let path = String::from_utf8_lossy(&rel);
                weight.store(path_weight(&path, false).to_bits(), Ordering::Relaxed);
                terms.clear();
                path_terms(&path, &mut scratch, |t, c| terms.push(key(PATH, t, c)));
                let name = &path[path.rfind('/').map_or(0, |i| i + 1)..];
                path_terms(name, &mut scratch, |t, c| terms.push(key(NAME, t, c)));
                each_defined_name(&buf, &path, |name| {
                    each_term(name, &mut scratch, |t, c| terms.push(key(DEFINED, t, c)));
                });
                let mut full = MAX_PENDING;
                each_term(&buf, &mut scratch, |t, c| {
                    terms.push(key(CONTENT, t, c));
                    // A large file repeats its words, so dropping repeats early keeps this list short.
                    if terms.len() == full {
                        terms.sort_unstable();
                        terms.dedup();
                        full = (terms.len() * 2).max(MAX_PENDING);
                    }
                });

                terms.sort_unstable();
                terms.dedup();
                if post.len() + terms.len() > RUN_POSTINGS && !post.is_empty() {
                    runs.push(spill(dir, &mut post, base, &written, &mut budget)?);
                    base = id;
                }
                post.extend(terms.iter().map(|t| t << RUN_BITS | (id - base) as u64));
                if large {
                    // One generated file can hold millions of words. Its buffers must not stay for the whole build.
                    (buf, terms) = (Vec::new(), Vec::new());
                }
            }
            if !post.is_empty() {
                runs.push(spill(dir, &mut post, base, &written, &mut budget)?);
            }
        }
    };
    let runs = std::thread::scope(|s| -> io::Result<Vec<Run>> {
        let handles: Vec<_> = (0..workers).map(|_| s.spawn(work)).collect();
        let mut runs = Vec::new();
        for h in handles {
            runs.extend(h.join().map_err(|_| io::Error::other("a worker panicked"))??);
        }
        Ok(runs)
    })?;

    for (f, weight) in files.iter().zip(weights) {
        w.write_all(&f.ctime.to_le_bytes())?;
        w.write_all(&f.size.to_le_bytes())?;
        let weight = weight.into_inner();
        if weight != 0 {
            h[TEXT_FILES] += 1;
            h[TEXT_BYTES] += u64::from(f.size);
        }
        w.write_all(&weight.to_le_bytes())?;
    }
    h[POSTINGS] = w.n;
    let sparse = merge(runs, &mut w)?;
    h[SPARSE] = w.n;
    for (term, at) in sparse {
        w.write_all(&term.to_le_bytes())?;
        w.write_all(&at.to_le_bytes())?;
    }
    h[TOMBS] = w.n;
    for t in tombs {
        w.write_all(&t.to_le_bytes())?;
    }
    h[END] = w.n;
    h[BASE] = base;
    let total = w.n;
    let mut f = w.inner.into_inner().map_err(|e| e.into_error())?;
    io::Seek::rewind(&mut f)?;
    for v in h {
        f.write_all(&v.to_le_bytes())?;
    }
    f.sync_all()?;
    fs::rename(&tmp, dir.join(name))?;
    // Make the new base durable before removing the delta needed by the old one.
    File::open(dir)?.sync_all()?;
    Ok(total + HEADER as u64 + written.into_inner())
}

fn merge(mut readers: Vec<Run>, w: &mut Counted<BufWriter<File>>) -> io::Result<Vec<(u64, u64)>> {
    let mut heap = BinaryHeap::with_capacity(readers.len());
    for (i, r) in readers.iter_mut().enumerate() {
        if let Some(v) = r.next()? {
            heap.push(Reverse((v, i)));
        }
    }
    let origin = w.n;
    let mut sparse = Vec::new();
    let (mut seen, mut prev) = (0u64, 0u64);
    let (mut ids, mut head) = (Vec::new(), Vec::new());
    let mut bits = Bits::default();
    while let Some(&Reverse((first, _))) = heap.peek() {
        let term = first >> ID_BITS;
        let mut last = None;
        while let Some(mut item) = heap.peek_mut() {
            let Reverse((mut v, i)) = *item;
            if v >> ID_BITS != term {
                break;
            }
            // Consecutive ids in this run precede every other run's ids for this term.
            loop {
                let id = v & ((1 << ID_BITS) - 1);
                if let Some(old) = last {
                    bits.push(id - old, &mut ids);
                } else {
                    put(&mut ids, id);
                }
                last = Some(id);
                match readers[i].next()? {
                    Some(next) if next >> ID_BITS == term => v = next,
                    Some(next) => {
                        *item = Reverse((next, i));
                        break;
                    }
                    None => {
                        std::collections::binary_heap::PeekMut::pop(item);
                        break;
                    }
                }
            }
        }
        bits.finish(&mut ids);
        if seen % BLOCK == 0 {
            sparse.push((term, w.n - origin));
            prev = 0;
        }
        head.clear();
        // Most lists fit in 3 to 9 bytes, so their length shares the term's varint.
        let tag = match ids.len() {
            3..=9 => ids.len() as u64 - 2,
            _ => 0,
        };
        put(&mut head, (term - prev) << 3 | tag);
        if tag == 0 {
            put(&mut head, ids.len() as u64);
        }
        w.write_all(&head)?;
        w.write_all(&ids)?;
        ids.clear();
        prev = term;
        seen += 1;
    }
    Ok(sparse)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("PAWGREP_DATA") {
        return d.into();
    }
    let base = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()).map(PathBuf::from);
    base.unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share"))
        .join("pawgrep")
}

fn dir_for(root: &Path) -> PathBuf {
    data_dir().join(format!("{:010x}", hash(2, &root.to_string_lossy())))
}

pub struct Report {
    pub files: usize,
    pub changed: usize,
    pub removed: usize,
    pub full: bool,
    pub written: u64,
    pub size: u64,
}

/// Build the index for `root`, or bring an existing one up to date.
pub fn build(root: &Path, force: bool) -> io::Result<Report> {
    match build_once(root, force) {
        // The old index cannot be read, so there is nothing to refresh.
        Err(e) if e.kind() == io::ErrorKind::InvalidData && !force => build_once(root, true),
        result => result,
    }
}

fn same_delta(root: &Path, dir: &Path, base: u64, fresh: &Listed, tombs: &[u32]) -> bool {
    let path = dir.join("delta.idx");
    let Some(delta) = Segment::open(&path, root) else {
        return fresh.files.is_empty() && tombs.is_empty() && matches!(path.try_exists(), Ok(false));
    };
    // Listed and the segment use the same path order and prefix encoding.
    delta.h[BASE] == base
        && delta.len() as usize == fresh.files.len()
        && delta.section(PATHS) == fresh.paths
        && delta.tombs() == tombs
        && fresh.files.iter().enumerate().all(|(id, f)| delta.meta(id as u32) == *f)
}

fn lock_index(dir: &Path) -> io::Result<File> {
    let lock = File::options().create(true).truncate(false).write(true).open(dir.join("lock"))?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::other("another process is indexing this tree"));
    }
    // Leftovers of a build that was killed.
    for e in fs::read_dir(dir)?.flatten() {
        if e.path().extension().is_some_and(|x| x == "tmp") {
            fs::remove_file(e.path())?;
        }
    }
    Ok(lock)
}

fn build_once(root: &Path, force: bool) -> io::Result<Report> {
    let dir = dir_for(root);
    fs::create_dir_all(&dir)?;
    let _lock = lock_index(&dir)?;
    let started = SystemTime::now();
    let (mut parts, incomplete) = list(root)?;
    let files = parts.iter().map(|p| p.files.len()).sum();
    let base = if force { None } else { Segment::open(&dir.join("base.idx"), root) };
    let mut report = Report { files, changed: files, removed: 0, full: true, written: 0, size: 0 };
    if let Some(b) = base {
        let mut fresh = Listed::default();
        let mut tombs = Vec::new();
        let mut id = 0;
        let mut old = b.section(PATHS);
        let (mut prior, mut prev) = (Vec::new(), Vec::new());
        if b.len() > 0 {
            read_path(&mut old, &mut prior).ok_or(io::ErrorKind::InvalidData)?;
        }
        let limit = (b.len() as usize / 8).max(1000);
        sorted(&parts, |path, f| {
            if fresh.files.len() > limit {
                return Ok(());
            }
            while id < b.len() && prior.as_slice() <= path {
                let same = prior == path;
                let old_id = id;
                id += 1;
                if id < b.len() {
                    read_path(&mut old, &mut prior).ok_or(io::ErrorKind::InvalidData)?;
                }
                if same && b.meta(old_id) == f {
                    return Ok(());
                }
                tombs.push(old_id);
                if same {
                    break;
                }
            }
            fresh.push(&prev, path, f);
            prev.clear();
            prev.extend_from_slice(path);
            Ok(())
        })?;
        tombs.extend(id..b.len());
        let small = fresh.files.len().max(tombs.len()) <= limit;
        if small && same_delta(root, &dir, b.h[BASE], &fresh, &tombs) {
            (report.changed, report.removed, report.full) = (0, 0, false);
            if !incomplete {
                // A verification updates the age without modifying bytes mapped by readers.
                let _ = File::open(dir.join("base.idx")).and_then(|f| f.set_modified(started));
            }
        } else if incomplete {
            return Err(io::Error::other("could not list all files, keeping the previous index"));
        } else if small {
            (report.changed, report.removed, report.full) = (fresh.files.len(), tombs.len(), false);
            let base = b.h[BASE];
            drop(b);
            parts.clear();
            report.written = write_segment(root, &dir, "delta.idx", vec![fresh], &tombs, base)?;
        }
    }
    if report.full {
        let id = u64::from(std::process::id()) << 40
            ^ SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
        report.written = write_segment(root, &dir, "base.idx", parts, &[], id)?;
        let _ = fs::remove_file(dir.join("delta.idx"));
    }
    report.size =
        ["base.idx", "delta.idx"].iter().filter_map(|n| fs::metadata(dir.join(n)).ok()).map(|m| m.len()).sum();
    Ok(report)
}

/// Delete the index for `root`. False when there was none.
pub fn drop_index(root: &Path) -> io::Result<bool> {
    let dir = dir_for(root);
    if !dir.try_exists()? {
        return Ok(false);
    }
    let _lock = lock_index(&dir)?;
    let remove = |name| match fs::remove_file(dir.join(name)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    let had = remove("base.idx")?;
    File::open(&dir)?.sync_all()?;
    // Keep the lock inode so a concurrent builder cannot acquire a different lock.
    remove("delta.idx")?;
    Ok(had)
}

pub struct Index {
    base: Segment,
    delta: Option<Segment>,
    root: PathBuf,
    prefix: Vec<u8>,
    stats: OnceLock<(usize, u64)>,
}

impl Index {
    /// The index that contains `root`, unless `root` is small enough to scan live.
    pub fn covering(root: &Path) -> Option<Self> {
        for top in root.ancestors() {
            let dir = dir_for(top);
            let Some(base) = Segment::open(&dir.join("base.idx"), top) else { continue };
            let mut prefix = root.strip_prefix(top).ok()?.as_os_str().as_encoded_bytes().to_vec();
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            let delta = Segment::open(&dir.join("delta.idx"), top).filter(|d| d.h[BASE] == base.h[BASE]);
            let ix = Self { base, delta, root: top.to_path_buf(), prefix, stats: OnceLock::new() };
            return (ix.count() >= LIVE_MAX_FILES as usize).then_some(ix);
        }
        None
    }

    pub fn age_note(&self) -> String {
        let made = self.delta.as_ref().map_or(self.base.h[CREATED], |d| d.h[CREATED]);
        let now = now();
        if now.saturating_sub(made) < 3600 {
            return String::new();
        }
        let verified = fs::metadata(dir_for(&self.root).join("base.idx")).map_or(0, |m| m.mtime().max(0) as u64);
        match now.saturating_sub(made.max(verified)) / 3600 {
            0 => String::new(),
            h if h < 48 => format!("note: index is {h}h old, newer files are missing\n"),
            h => format!("note: index is {} days old, newer files are missing. Run `pawgrep index`.\n", h / 24),
        }
    }

    /// Files in scope, without the ones a refresh replaced or removed.
    fn count(&self) -> usize {
        let within =
            |ids: &[u32], (a, b): (u32, u32)| ids.partition_point(|&i| i < b) - ids.partition_point(|&i| i < a);
        self.segments()
            .iter()
            .map(|(s, tombs)| {
                let r = s.range(&self.prefix);
                (r.1 - r.0) as usize - within(tombs, r)
            })
            .sum()
    }

    /// Only files accepted by read_text contribute to BM25. A zero weight marks skipped files.
    fn stats(&self) -> (usize, u64) {
        *self.stats.get_or_init(|| {
            let (mut count, mut bytes) = (0, 0u64);
            for (s, tombs) in self.segments() {
                let (a, b) = s.range(&self.prefix);
                if (a, b) == (0, s.len()) {
                    count += s.h[TEXT_FILES] as usize;
                    bytes += s.h[TEXT_BYTES];
                } else {
                    for id in a..b {
                        if s.weight(id) > 0.0 {
                            count += 1;
                            bytes += u64::from(s.meta(id).size);
                        }
                    }
                }
                for id in tombs {
                    if (a..b).contains(&id) && s.weight(id) > 0.0 {
                        count = count.saturating_sub(1);
                        bytes = bytes.saturating_sub(u64::from(s.meta(id).size));
                    }
                }
            }
            (count, bytes)
        })
    }

    pub fn mean_len(&self) -> usize {
        let (count, bytes) = self.stats();
        (bytes / count.max(1) as u64) as usize
    }

    fn segments(&self) -> Vec<(&Segment, Vec<u32>)> {
        let tombs = self.delta.as_ref().map(Segment::tombs).unwrap_or_default();
        let mut v = vec![(&self.base, tombs)];
        v.extend(self.delta.as_ref().map(|d| (d, Vec::new())));
        v
    }

    fn full(&self, seg: &Segment, id: u32) -> PathBuf {
        self.root.join(std::ffi::OsStr::from_bytes(&seg.path(id)))
    }

    /// Up to `k` files worth reading, the number of files holding each term, and the number of files in scope.
    pub fn candidates(&self, terms: &[Term], k: usize) -> (Vec<PathBuf>, Vec<usize>, usize) {
        let segments = self.segments();
        let ranges: Vec<_> = segments.iter().map(|(s, _)| s.range(&self.prefix)).collect();
        let total = self.stats().0;
        // Files a refresh replaced must not count, or the refresh alone would change the ranking.
        let live = |mut ids: Vec<u32>, tombs: &[u32]| {
            if !tombs.is_empty() {
                ids.retain(|id| tombs.binary_search(id).is_err());
            }
            ids
        };
        let mut above = Vec::new();
        path_terms(&String::from_utf8_lossy(&self.prefix), &mut String::new(), |t, c| above.push((t.to_string(), c)));
        let mut df = vec![0; terms.len()];
        let mut scores: Vec<_> = ranges
            .iter()
            .map(|r| {
                let len = (r.1 - r.0) as usize;
                (vec![0.0; len], vec![0u64; len.div_ceil(64)])
            })
            .collect();
        for (t, term) in terms.iter().enumerate() {
            let lists: Vec<_> = segments
                .iter()
                .zip(&ranges)
                .map(|((s, tombs), &r)| {
                    // A plain foowriter is indexed as one stemmed word in both namespaces.
                    let fallback = term.compound.then(|| stem(&term.text));
                    let matches = |t: &str, c: bool| {
                        if c {
                            term.compound && t == term.text
                        } else {
                            !term.compound && t == term.text || Some(t) == fallback
                        }
                    };
                    let postings = |kind| {
                        let mut ids = s.postings(key(kind, &term.text, term.compound), r);
                        if let Some(t) = fallback {
                            ids.extend(s.postings(key(kind, t, false), r));
                            ids.sort_unstable();
                            ids.dedup();
                        }
                        ids
                    };
                    let content = postings(CONTENT);
                    let names = postings(NAME);
                    // Every file below the requested root shares its name, so only the rest of the path counts.
                    let path = if above.iter().any(|(t, c)| matches(t, *c)) {
                        let mut buf = String::new();
                        let (mut input, mut path) = s.paths_from(r.0);
                        let mut contains = |part: &[u8]| {
                            let mut found = false;
                            path_terms(&String::from_utf8_lossy(part), &mut buf, |t, c| found |= matches(t, c));
                            found
                        };
                        let mut dir = Vec::new();
                        let mut in_dir = false;
                        (r.0..r.1)
                            .filter(|&id| {
                                if read_path(&mut input, &mut path).is_none() || s.weight(id) == 0.0 {
                                    return false;
                                }
                                let Some(rel) = path.strip_prefix(self.prefix.as_slice()) else {
                                    return false;
                                };
                                // Split at a word boundary so adjacent files can reuse the directory match.
                                let end = memchr::memrchr(b'/', rel).map_or(0, |i| i + 1);
                                if dir != rel[..end] {
                                    dir.clear();
                                    dir.extend_from_slice(&rel[..end]);
                                    in_dir = contains(&dir);
                                }
                                in_dir || names.binary_search(&id).is_ok() && contains(&rel[end..])
                            })
                            .collect()
                    } else {
                        postings(PATH)
                    };
                    [live(content, tombs), live(path, tombs), live(names, tombs), live(postings(DEFINED), tombs)]
                })
                .collect();
            df[t] = lists.iter().map(|l| l[0].len()).sum();
            // One weight per term across both segments, so a refresh cannot reorder unchanged files.
            for (kind, weight) in [(0, 1.0), (1, 0.8), (2, 0.8), (3, 0.8)] {
                let d = lists.iter().map(|l| l[kind].len()).sum::<usize>() as f32;
                let idf = (1.0 + (total as f32 - d + 0.5).max(0.0) / (d + 0.5)).ln();
                for ((list, (scores, hits)), r) in lists.iter().zip(&mut scores).zip(&ranges) {
                    for id in &list[kind] {
                        let i = (id - r.0) as usize;
                        scores[i] += idf * weight;
                        hits[i / 64] |= 1 << (i % 64);
                    }
                }
            }
        }
        if k == 0 {
            return (Vec::new(), df, total);
        }
        let mut ranked: Vec<(f32, usize, u32)> = Vec::new();
        // Ties fall back to the path, so the cut does not depend on which segment holds a file.
        let order = |a: &(f32, usize, u32), b: &(f32, usize, u32)| {
            b.0.total_cmp(&a.0).then_with(|| {
                if a.1 == b.1 { a.2.cmp(&b.2) } else { segments[a.1].0.path(a.2).cmp(&segments[b.1].0.path(b.2)) }
            })
        };
        let mut cutoff = 0.0;
        for (n, ((seg, _), r)) in segments.iter().zip(&ranges).enumerate() {
            let (scores, hits) = &scores[n];
            for (block, &mask) in hits.iter().enumerate() {
                let mut mask = mask;
                while mask != 0 {
                    let i = block * 64 + mask.trailing_zeros() as usize;
                    mask &= mask - 1;
                    // Both size and path can only reduce the score. Keep ties for the path comparison.
                    let score = scores[i];
                    if score <= 0.0 || score < cutoff {
                        continue;
                    }
                    let id = r.0 + i as u32;
                    let penalty = 1.0 + seg.meta(id).size.min(120_000) as f32 / 300_000.0;
                    let adjusted = score / penalty * seg.weight(id);
                    if adjusted >= cutoff {
                        ranked.push((adjusted, n, id));
                    }
                    if ranked.len() == k.saturating_mul(2) {
                        cutoff = ranked.select_nth_unstable_by(k, order).1.0;
                        ranked.truncate(k);
                    }
                }
            }
        }
        if ranked.len() > k {
            ranked.select_nth_unstable_by(k, order);
            ranked.truncate(k);
        }
        (ranked.iter().map(|&(_, n, id)| self.full(segments[n].0, id)).collect(), df, total)
    }

    /// Up to `cap` files that use `name`, files named after it or its owner first, and how many use it in total.
    /// `None` when the index does not hold names like this one.
    pub fn files_with_symbol(&self, name: &str, owner: Option<&str>, cap: usize) -> Option<(Vec<PathBuf>, usize)> {
        // The namespace-free word that stands for a name: the whole compound, or else its only part.
        let word_of = |name: &str| {
            let mut word: Option<(String, bool)> = None;
            each_term(name.as_bytes(), &mut String::new(), |t, compound| {
                if compound || word.is_none() {
                    word = Some((t.to_string(), compound));
                }
            });
            word
        };
        let (word, compound) = word_of(name)?;
        let owner_word = owner.and_then(word_of);
        let mut found = BinaryHeap::<(u8, PathBuf)>::new();
        let mut total = 0;
        for (seg, tombs) in self.segments() {
            let (a, b) = seg.range(&self.prefix);
            let with_owner =
                owner_word.as_ref().map(|(w, c)| seg.postings(key(CONTENT, w, *c), (a, b))).unwrap_or_default();
            let defined = seg.postings(key(DEFINED, &word, compound), (a, b));
            let (mut input, mut path, mut next) = (&[][..], Vec::new(), 0);
            for id in seg.postings(key(CONTENT, &word, compound), (a, b)) {
                if tombs.binary_search(&id).is_ok() {
                    continue;
                }
                total += 1;
                // Ids increase, so decode each shared prefix at most once per block.
                let start = id as usize / PATH_BLOCK * PATH_BLOCK;
                if next <= start {
                    (input, path) = seg.paths_from(start as u32);
                    next = start;
                }
                while next <= id as usize {
                    if read_path(&mut input, &mut path).is_none() {
                        path.clear();
                    }
                    next += 1;
                }
                let rel = Path::new(std::ffi::OsStr::from_bytes(&path));
                let stem = rel.file_stem().unwrap_or_default().to_string_lossy();
                let named = stem == name || owner.is_some_and(|o| stem == o);
                let missing = |ids: &[u32]| u8::from(ids.binary_search(&id).is_err());
                let rank = if named { 0 } else { 1 + 2 * missing(&defined) + missing(&with_owner) };
                if found.len() < cap {
                    found.push((rank, rel.to_owned()));
                } else if let Some(mut worst) = found.peek_mut()
                    && (rank, rel) < (worst.0, worst.1.as_path())
                {
                    *worst = (rank, rel.to_owned());
                }
            }
        }
        Some((found.into_sorted_vec().into_iter().map(|(_, p)| self.root.join(p)).collect(), total))
    }
}

/// Seconds a build took, for the CLI.
pub fn timed(root: &Path, force: bool) -> io::Result<(Report, f32)> {
    let t = Instant::now();
    build(root, force).map(|r| (r, t.elapsed().as_secs_f32()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::query_terms;

    fn segment(dir: &Path, root: &Path, name: &str, files: &[(&str, &[u8])], tombs: &[u32]) -> Segment {
        let mut listed = Listed::default();
        let mut prev = &[][..];
        for &(path, bytes) in files {
            let full = root.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, bytes).unwrap();
            listed.push(prev, path.as_bytes(), Meta { ctime: 1, size: bytes.len() as u32 });
            prev = path.as_bytes();
        }
        write_segment(root, dir, name, vec![listed], tombs, 1).unwrap();
        Segment::open(&dir.join(name), root).unwrap()
    }

    fn index(dir: &Path, prefix: &str, files: &[(&str, &[u8])]) -> Index {
        let root = dir.join("project");
        let base = segment(dir, &root, "base.idx", files, &[]);
        Index { base, delta: None, root, prefix: prefix.as_bytes().to_vec(), stats: OnceLock::new() }
    }

    #[test]
    fn symbol_cap_keeps_path_order_and_late_named_matches_across_segments() {
        let dir = tempfile::tempdir().unwrap();
        let mut ix = index(dir.path(), "", &[("a.rs", b"quartz"), ("a/a.rs", b"quartz"), ("b.rs", b"quartz")]);
        ix.delta = Some(segment(dir.path(), &ix.root, "delta.idx", &[("quartz.rs", b"quartz")], &[2]));
        let (paths, total) = ix.files_with_symbol("quartz", None, 2).unwrap();
        assert_eq!(total, 3);
        assert_eq!(paths, [ix.root.join("quartz.rs"), ix.root.join("a/a.rs")]);
        assert_eq!(ix.files_with_symbol("quartz", None, 0), Some((Vec::new(), 3)));
    }

    #[test]
    fn candidate_cutoff_keeps_later_ties_and_better_matches() {
        let dir = tempfile::tempdir().unwrap();
        let base =
            [("a.rs", b"pear".as_slice()), ("b.rs", b"pear"), ("c.rs", b"pear"), ("d.rs", b"pear"), ("e.rs", b"pear")];
        let mut ix = index(dir.path(), "", &base);
        let fresh = [("aa.rs", b"pear".as_slice()), ("z.rs", b"pear mango")];
        ix.delta = Some(segment(dir.path(), &ix.root, "delta.idx", &fresh, &[0]));
        let terms = query_terms("pear mango");
        let (mut paths, df, total) = ix.candidates(&terms, 2);
        paths.sort();
        assert_eq!(paths, [ix.root.join("aa.rs"), ix.root.join("z.rs")]);
        assert_eq!(ix.candidates(&terms, 0), (vec![], df, total));
    }

    #[test]
    fn postings_clip_consecutive_ids_at_both_ends() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..160).map(|id| format!("{id:03}.rs")).collect();
        let files: Vec<_> = paths.iter().map(|p| (p.as_str(), b"quartz".as_slice())).collect();
        let ix = index(dir.path(), "", &files);
        for (start, end) in [(0, 160), (3, 10), (15, 101), (64, 128), (74, 74), (155, 160)] {
            assert_eq!(ix.base.postings(key(CONTENT, "quartz", false), (start, end)), (start..end).collect::<Vec<_>>());
        }
    }

    #[test]
    fn prefix_matches_depend_on_the_relative_directory_and_file_name() {
        let dir = tempfile::tempdir().unwrap();
        let ix = index(
            dir.path(),
            "scope/",
            &[
                ("scope/other/first.rs", b"real"),
                ("scope/other/scope.rs", b"real"),
                ("scope/scope/a.rs", b"real"),
                ("scope/scope/b.rs", b"real"),
                ("scope/z/c.rs", b"real"),
            ],
        );
        assert_eq!(
            ix.candidates(&query_terms("scope"), 5).0,
            [ix.root.join("scope/other/scope.rs"), ix.root.join("scope/scope/a.rs"), ix.root.join("scope/scope/b.rs"),]
        );
    }

    #[test]
    fn mean_excludes_other_directories_and_replaced_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut ix = index(dir.path(), "src/", &[("other.rs", b"outside"), ("src/a", b"old"), ("src/b", b"same")]);
        ix.delta = Some(segment(dir.path(), &ix.root, "delta.idx", &[("src/a", b"new name")], &[1]));
        assert_eq!(ix.mean_len(), 6);
        assert_eq!(ix.stats(), (2, 12));
    }

    #[test]
    fn only_searchable_files_count_toward_document_frequency() {
        let dir = tempfile::tempdir().unwrap();
        let ix = index(dir.path(), "", &[("binary", b"null\0byte"), ("empty", b""), ("real", b"quartz")]);
        let (_, df, total) = ix.candidates(&query_terms("quartz"), 1);
        assert_eq!((df, total), (vec![1], 1));
    }

    #[test]
    fn skipped_paths_cannot_displace_a_real_prefix_match() {
        let dir = tempfile::tempdir().unwrap();
        let ix = index(dir.path(), "quartz/", &[("quartz/a_quartz.rs", b""), ("quartz/z_quartz.rs", b"real")]);
        assert_eq!(ix.candidates(&query_terms("quartz"), 1).0, [ix.root.join("quartz/z_quartz.rs")]);
    }

    #[test]
    fn compound_matches_stemmed_paths_even_under_a_matching_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let mut ix = index(
            dir.path(),
            "",
            &[
                ("foowriter.rs", b"real"),
                ("nested/foowriter/foowriter.rs", b"real"),
                ("nested/foowriter/other.rs", b"other"),
            ],
        );
        let terms = [Term { text: "foowriter".into(), compound: true }];
        assert!(ix.candidates(&terms, 3).0.contains(&ix.root.join("foowriter.rs")));
        ix.prefix = b"nested/foowriter/".to_vec();
        ix.stats = OnceLock::new();
        assert_eq!(ix.candidates(&terms, 3).0, [ix.root.join("nested/foowriter/foowriter.rs")]);
    }

    #[test]
    fn gaps_cross_word_boundaries_and_round_trip_the_largest_run_key() {
        let dir = tempfile::tempdir().unwrap();
        let max = (1u64 << (40 + RUN_BITS)) - 1;
        for limit in [usize::MAX, 0, 16384] {
            for mut keys in [
                vec![max],
                (0..=52).map(|n| (1u64 << n) - 1).collect(),
                (0..20000).map(|i| i * 19 + 3).chain([max]).collect(),
            ] {
                let want = keys.clone();
                let mut budget = limit;
                let written = AtomicU64::new(0);
                let mut run = spill(dir.path(), &mut keys, 0, &written, &mut budget).unwrap();
                assert_eq!(written.into_inner() == 0, budget < limit);
                for key in want {
                    let expected = (key >> RUN_BITS) << ID_BITS | (key & (RUN_FILES as u64 - 1));
                    assert_eq!(run.next().unwrap(), Some(expected));
                }
                assert_eq!(run.next().unwrap(), None);
            }
        }
    }
}

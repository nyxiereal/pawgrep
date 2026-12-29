//! Optional on-disk index for trees too large to scan live.
//!
//! It stores which files contain which terms, and nothing else. Results are always scored from the files themselves,
//! so a stale index can miss a new file but can never show old text. A full build spills sorted runs and merges them
//! once. A refresh writes one small delta file against the untouched base.
use crate::files::{self, read_text};
use crate::search::{path_terms, path_weight};
use crate::text::{Term, each_term, stem};
use memmap2::Mmap;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAGIC: u64 = u64::from_le_bytes(*b"PAWGREP2");
const SLOTS: usize = 14;
const HEADER: usize = SLOTS * 8;
const ID_BITS: u32 = 24;
const BLOCK: u64 = 64;
/// Below this many files a live scan is fast enough and always current.
const LIVE_MAX_FILES: u32 = 20_000;
/// Postings each worker holds before it spills a sorted run, 8 bytes each.
const RUN_POSTINGS: usize = 2 << 20;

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
            && h[METAS] - h[OFFSETS] >= (h[FILES] + 1) * 4
            && h[POSTINGS] - h[METAS] >= h[FILES] * 12;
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

    fn path(&self, id: u32) -> &[u8] {
        let (a, b) = (self.u32_at(OFFSETS, id as usize), self.u32_at(OFFSETS, id as usize + 1));
        self.section(PATHS).get(a as usize..b as usize).unwrap_or_default()
    }

    fn meta(&self, id: u32) -> Meta {
        let at = id as usize * 3;
        let ctime = u64::from(self.u32_at(METAS, at)) | u64::from(self.u32_at(METAS, at + 1)) << 32;
        Meta { ctime, size: self.u32_at(METAS, at + 2) }
    }

    /// Ids of files under `prefix`. Ids follow path order, so a directory is one contiguous range.
    fn range(&self, prefix: &[u8]) -> (u32, u32) {
        let find = |past: &dyn Fn(&[u8]) -> bool| {
            let (mut lo, mut hi) = (0, self.len());
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if past(self.path(mid)) { hi = mid } else { lo = mid + 1 }
            }
            lo
        };
        let start = find(&|p| p >= prefix);
        (start, find(&|p| p >= prefix && !p.starts_with(prefix)).max(start))
    }

    fn tombs(&self) -> Vec<u32> {
        self.section(TOMBS).as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect()
    }

    /// File ids for a term, in ascending order.
    fn postings(&self, term: u64) -> Vec<u32> {
        self.find(term).unwrap_or_default()
    }

    fn find(&self, term: u64) -> Option<Vec<u32>> {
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
        let mut h = 0;
        for _ in 0..BLOCK {
            h += take(&mut b)?;
            let count = take(&mut b)?;
            let bytes = take(&mut b)? as usize;
            if h == term {
                let mut ids = Vec::with_capacity((count as usize).min(self.len() as usize));
                let mut list = b.get(..bytes)?;
                let mut id = 0;
                while !list.is_empty() {
                    id += take(&mut list)?;
                    ids.push(u32::try_from(id).ok().filter(|&i| i < self.len())?);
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

struct Listed {
    arena: Vec<u8>,
    files: Vec<(u32, u32, u64, u32)>,
}

/// Every candidate file under `root`, sorted by path.
fn list(root: &Path) -> io::Result<Listed> {
    let (parts, _) = files::walk(
        root,
        files::threads(),
        None,
        || Listed { arena: Vec::new(), files: Vec::new() },
        |l, p| {
            let (Ok(rel), Ok(m)) = (p.strip_prefix(root), p.symlink_metadata()) else { return };
            let rel = rel.as_os_str().as_encoded_bytes();
            // The change time also moves when a tool restores an old modification time.
            let ctime = (m.ctime() as u64).wrapping_mul(1_000_000_000).wrapping_add(m.ctime_nsec() as u64);
            l.files.push((l.arena.len() as u32, rel.len() as u32, ctime, m.size().min(u64::from(u32::MAX)) as u32));
            l.arena.extend_from_slice(rel);
        },
    );
    let mut all = Listed { arena: Vec::new(), files: Vec::new() };
    all.arena.reserve_exact(parts.iter().map(|p| p.arena.len()).sum());
    all.files.reserve_exact(parts.iter().map(|p| p.files.len()).sum());
    for p in parts {
        let base = all.arena.len() as u32;
        all.arena.extend_from_slice(&p.arena);
        all.files.extend(p.files.iter().map(|f| (f.0 + base, f.1, f.2, f.3)));
    }
    if all.arena.len() > u32::MAX as usize || all.files.len() >= 1 << ID_BITS {
        return Err(io::Error::other("too many files for one index, index a subdirectory instead"));
    }
    let Listed { arena, files } = &mut all;
    files.sort_unstable_by(|a, b| slice(arena, a).cmp(slice(arena, b)));
    Ok(all)
}

fn slice<'a>(arena: &'a [u8], f: &(u32, u32, u64, u32)) -> &'a [u8] {
    &arena[f.0 as usize..f.0 as usize + f.1 as usize]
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

struct Run {
    r: BufReader<io::Take<File>>,
    last: u64,
}

impl Run {
    fn next(&mut self) -> io::Result<Option<u64>> {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let mut c = [0u8];
            if self.r.read(&mut c)? == 0 {
                return if shift == 0 { Ok(None) } else { Err(io::ErrorKind::UnexpectedEof.into()) };
            }
            v |= u64::from(c[0] & 0x7f) << shift;
            if c[0] < 0x80 {
                self.last += v;
                return Ok(Some(self.last));
            }
            shift += 7;
        }
    }
}

fn spill(
    dir: &Path,
    buf: &mut Vec<u64>,
    runs: &Mutex<Vec<PathBuf>>,
    serial: &AtomicU64,
    written: &AtomicU64,
) -> io::Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    buf.sort_unstable();
    let path = dir.join(format!("run-{}.tmp", serial.fetch_add(1, Ordering::Relaxed)));
    let mut w = Counted { inner: BufWriter::with_capacity(1 << 20, File::create(&path)?), n: 0 };
    let (mut last, mut enc) = (0, Vec::with_capacity(10));
    for &v in buf.iter() {
        enc.clear();
        put(&mut enc, v - last);
        w.write_all(&enc)?;
        last = v;
    }
    w.flush()?;
    written.fetch_add(w.n, Ordering::Relaxed);
    buf.clear();
    runs.lock().map_err(|_| io::Error::other("a worker panicked"))?.push(path);
    Ok(())
}

/// Write a segment holding `files`, and return the bytes written, temporary runs included.
fn write_segment(root: &Path, dir: &Path, name: &str, l: &Listed, tombs: &[u32], base: u64) -> io::Result<u64> {
    let (next, serial, written) = (AtomicU32::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let (text_files, text_bytes) = (AtomicU64::new(0), AtomicU64::new(0));
    let runs = Mutex::new(Vec::new());
    let work = || -> io::Result<()> {
        let mut post: Vec<u64> = Vec::with_capacity(RUN_POSTINGS.min(l.files.len() * 256 + 1024));
        let (mut buf, mut scratch, mut terms) = (Vec::new(), String::new(), Vec::<u64>::new());
        loop {
            let from = next.fetch_add(64, Ordering::Relaxed) as usize;
            if from >= l.files.len() {
                return spill(dir, &mut post, &runs, &serial, &written);
            }
            for id in from..(from + 64).min(l.files.len()) {
                let rel = slice(&l.arena, &l.files[id]);
                terms.clear();
                // SAFETY: these bytes came from `as_encoded_bytes` on this platform.
                let name = unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(rel) };
                if !read_text(&root.join(name), &mut buf) {
                    continue;
                }
                text_files.fetch_add(1, Ordering::Relaxed);
                text_bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
                path_terms(&String::from_utf8_lossy(rel), &mut scratch, |t| terms.push(hash(PATH, t)));
                each_term(&buf, &mut scratch, |t, _| terms.push(hash(CONTENT, t)));
                terms.sort_unstable();
                terms.dedup();
                if post.len() + terms.len() > RUN_POSTINGS {
                    spill(dir, &mut post, &runs, &serial, &written)?;
                }
                post.extend(terms.iter().map(|t| t << ID_BITS | id as u64));
            }
        }
    };
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..files::threads()).map(|_| s.spawn(work)).collect();
        handles.into_iter().try_for_each(|h| h.join().map_err(|_| io::Error::other("a worker panicked"))?)
    })?;

    let tmp = dir.join(format!("{name}.tmp"));
    let mut w = Counted { inner: BufWriter::with_capacity(1 << 20, File::create(&tmp)?), n: 0 };
    let mut h = [0u64; SLOTS];
    w.write_all(&[0; HEADER])?;
    h[0] = MAGIC;
    h[CREATED] = now();
    h[FILES] = l.files.len() as u64;
    h[ROOT] = w.n;
    w.write_all(root.as_os_str().as_encoded_bytes())?;
    h[PATHS] = w.n;
    for f in &l.files {
        w.write_all(slice(&l.arena, f))?;
    }
    h[OFFSETS] = w.n;
    let mut at = 0u32;
    w.write_all(&at.to_le_bytes())?;
    for f in &l.files {
        at += f.1;
        w.write_all(&at.to_le_bytes())?;
    }
    h[METAS] = w.n;
    for f in &l.files {
        w.write_all(&f.2.to_le_bytes())?;
        w.write_all(&f.3.to_le_bytes())?;
    }
    h[POSTINGS] = w.n;
    let sparse = merge(&runs.into_inner().map_err(|_| io::Error::other("a worker panicked"))?, &mut w)?;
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
    h[TEXT_FILES] = text_files.into_inner();
    h[TEXT_BYTES] = text_bytes.into_inner();
    let total = w.n;
    let mut f = w.inner.into_inner().map_err(|e| e.into_error())?;
    io::Seek::rewind(&mut f)?;
    for v in h {
        f.write_all(&v.to_le_bytes())?;
    }
    f.sync_all()?;
    fs::rename(&tmp, dir.join(name))?;
    Ok(total + written.into_inner())
}

fn merge(runs: &[PathBuf], w: &mut Counted<BufWriter<File>>) -> io::Result<Vec<(u64, u64)>> {
    let mut readers = Vec::with_capacity(runs.len());
    let mut heap = BinaryHeap::with_capacity(runs.len());
    for (i, p) in runs.iter().enumerate() {
        let mut r = Run { r: BufReader::with_capacity(1 << 16, File::open(p)?.take(u64::MAX)), last: 0 };
        // The open handle keeps the data, so an interrupted merge leaves no run behind.
        fs::remove_file(p)?;
        if let Some(v) = r.next()? {
            heap.push(Reverse((v, i)));
        }
        readers.push(r);
    }
    let origin = w.n;
    let mut sparse = Vec::new();
    let (mut term, mut count, mut last_id, mut seen, mut prev) = (None, 0u64, 0u64, 0u64, 0u64);
    let (mut ids, mut head) = (Vec::new(), Vec::new());
    let mut finish = |term: u64, count: u64, ids: &mut Vec<u8>, w: &mut Counted<BufWriter<File>>| -> io::Result<()> {
        if seen % BLOCK == 0 {
            sparse.push((term, w.n - origin));
            prev = 0;
        }
        head.clear();
        put(&mut head, term - prev);
        put(&mut head, count);
        put(&mut head, ids.len() as u64);
        w.write_all(&head)?;
        w.write_all(ids)?;
        ids.clear();
        prev = term;
        seen += 1;
        Ok(())
    };
    while let Some(mut top) = heap.peek_mut() {
        let Reverse((v, i)) = *top;
        match readers[i].next()? {
            Some(n) => *top = Reverse((n, i)),
            None => drop(std::collections::binary_heap::PeekMut::pop(top)),
        }
        let (t, id) = (v >> ID_BITS, v & ((1 << ID_BITS) - 1));
        if term != Some(t) {
            if let Some(old) = term {
                finish(old, count, &mut ids, w)?;
            }
            (term, count, last_id) = (Some(t), 0, 0);
        }
        put(&mut ids, id - last_id);
        last_id = id;
        count += 1;
    }
    if let Some(old) = term {
        finish(old, count, &mut ids, w)?;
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
    let dir = dir_for(root);
    fs::create_dir_all(&dir)?;
    let lock = File::create(dir.join("lock"))?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::other("another process is indexing this tree"));
    }
    // Leftovers of a build that was killed.
    for e in fs::read_dir(&dir)?.flatten() {
        if e.path().extension().is_some_and(|x| x == "tmp") {
            fs::remove_file(e.path())?;
        }
    }
    let mut l = list(root)?;
    let files = l.files.len();
    let base = if force { None } else { Segment::open(&dir.join("base.idx"), root) };
    let mut report = Report { files, changed: files, removed: 0, full: true, written: 0, size: 0 };
    if let Some(b) = base {
        let mut fresh = Vec::new();
        let mut tombs = Vec::new();
        let mut id = 0;
        for f in &l.files {
            let path = slice(&l.arena, f);
            while id < b.len() && b.path(id) < path {
                tombs.push(id);
                id += 1;
            }
            if id < b.len() && b.path(id) == path {
                let m = b.meta(id);
                if (m.ctime, m.size) != (f.2, f.3) {
                    tombs.push(id);
                    fresh.push(*f);
                }
                id += 1;
            } else {
                fresh.push(*f);
            }
        }
        tombs.extend(id..b.len());
        if fresh.len().max(tombs.len()) <= (b.len() as usize / 8).max(1000) {
            (report.changed, report.removed, report.full) = (fresh.len(), tombs.len(), false);
            l.files = fresh;
            report.written = write_segment(root, &dir, "delta.idx", &l, &tombs, b.h[BASE])?;
        }
    }
    if report.full {
        let id = u64::from(std::process::id()) << 40
            ^ SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
        report.written = write_segment(root, &dir, "base.idx", &l, &[], id)?;
        let _ = fs::remove_file(dir.join("delta.idx"));
    }
    report.size =
        ["base.idx", "delta.idx"].iter().filter_map(|n| fs::metadata(dir.join(n)).ok()).map(|m| m.len()).sum();
    Ok(report)
}

/// Delete the index for `root`. False when there was none.
pub fn drop_index(root: &Path) -> io::Result<bool> {
    let dir = dir_for(root);
    if Segment::open(&dir.join("base.idx"), root).is_none() {
        return Ok(false);
    }
    fs::remove_dir_all(dir)?;
    Ok(true)
}

pub struct Index {
    base: Segment,
    delta: Option<Segment>,
    root: PathBuf,
    prefix: Vec<u8>,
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
            let ix = Self { base, delta, root: top.to_path_buf(), prefix };
            return (ix.count() >= LIVE_MAX_FILES as usize).then_some(ix);
        }
        None
    }

    pub fn age_note(&self) -> String {
        let made = self.delta.as_ref().map_or(self.base.h[CREATED], |d| d.h[CREATED]);
        match now().saturating_sub(made) / 3600 {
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

    pub fn mean_len(&self) -> usize {
        let sum = |slot: usize| self.base.h[slot] + self.delta.as_ref().map_or(0, |d| d.h[slot]);
        (sum(TEXT_BYTES) / sum(TEXT_FILES).max(1)) as usize
    }

    fn segments(&self) -> Vec<(&Segment, Vec<u32>)> {
        let tombs = self.delta.as_ref().map(Segment::tombs).unwrap_or_default();
        let mut v = vec![(&self.base, tombs)];
        v.extend(self.delta.as_ref().map(|d| (d, Vec::new())));
        v
    }

    fn full(&self, seg: &Segment, id: u32) -> PathBuf {
        // SAFETY: these bytes came from `as_encoded_bytes` on this platform.
        self.root.join(unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(seg.path(id)) })
    }

    /// Up to `k` files worth reading, the number of files holding each term, and the number of files in scope.
    pub fn candidates(&self, terms: &[Term], k: usize) -> (Vec<PathBuf>, Vec<usize>, usize) {
        let segments = self.segments();
        let ranges: Vec<_> = segments.iter().map(|(s, _)| s.range(&self.prefix)).collect();
        let total = self.count();
        // Files a refresh replaced must not count, or the refresh alone would change the ranking.
        let live = |ids: Vec<u32>, tombs: &[u32], (a, b): (u32, u32)| -> Vec<u32> {
            let ids = &ids[ids.partition_point(|&i| i < a)..ids.partition_point(|&i| i < b)];
            ids.iter().copied().filter(|i| tombs.binary_search(i).is_err()).collect()
        };
        let mut above = Vec::new();
        path_terms(&String::from_utf8_lossy(&self.prefix), &mut String::new(), |t| above.push(t.to_string()));
        let mut df = vec![0; terms.len()];
        let mut scores: Vec<Vec<f32>> = ranges.iter().map(|r| vec![0.0; (r.1 - r.0) as usize]).collect();
        for (t, term) in terms.iter().enumerate() {
            let lists: Vec<_> = segments
                .iter()
                .zip(&ranges)
                .map(|((s, tombs), &r)| {
                    let mut content = s.postings(hash(CONTENT, &term.text));
                    if term.compound {
                        // `FooWriter` also names a plain `foowriter`, which is indexed as one stemmed word.
                        content.extend(s.postings(hash(CONTENT, stem(&term.text))));
                        content.sort_unstable();
                        content.dedup();
                    }
                    // Every file below the requested root shares its name, so only the rest of the path counts.
                    let path = if above.contains(&term.text) {
                        let mut buf = String::new();
                        let names = |id: &u32| {
                            let mut found = false;
                            let rel = &s.path(*id)[self.prefix.len()..];
                            path_terms(&String::from_utf8_lossy(rel), &mut buf, |t| found |= t == term.text);
                            found
                        };
                        (r.0..r.1).filter(names).collect()
                    } else {
                        s.postings(hash(PATH, &term.text))
                    };
                    [live(content, tombs, r), live(path, tombs, r)]
                })
                .collect();
            df[t] = lists.iter().map(|l| l[0].len()).sum();
            // One weight per term across both segments, so a refresh cannot reorder unchanged files.
            for (kind, weight) in [(0, 1.0), (1, 1.2)] {
                let d = lists.iter().map(|l| l[kind].len()).sum::<usize>() as f32;
                let idf = (1.0 + (total as f32 - d + 0.5).max(0.0) / (d + 0.5)).ln();
                for ((list, scores), r) in lists.iter().zip(&mut scores).zip(&ranges) {
                    for id in &list[kind] {
                        scores[(id - r.0) as usize] += idf * weight;
                    }
                }
            }
        }
        let mut ranked: Vec<(f32, usize, u32)> = Vec::new();
        for (n, ((seg, tombs), r)) in segments.iter().zip(&ranges).enumerate() {
            for (i, &score) in scores[n].iter().enumerate() {
                let id = r.0 + i as u32;
                if score > 0.0 && tombs.binary_search(&id).is_err() {
                    // Large files hold many words by chance.
                    ranked.push((score / (1.0 + seg.meta(id).size as f32 / 300_000.0), n, id));
                }
            }
        }
        // Ties fall back to the path, so the cut does not depend on which segment holds a file.
        let order = |a: &(f32, usize, u32), b: &(f32, usize, u32)| {
            b.0.total_cmp(&a.0).then_with(|| segments[a.1].0.path(a.2).cmp(segments[b.1].0.path(b.2)))
        };
        let keep = |v: &mut Vec<(f32, usize, u32)>, k: usize| {
            if v.len() > k {
                v.select_nth_unstable_by(k, order);
                v.truncate(k);
            }
        };
        for r in &mut ranked {
            r.0 *= path_weight(&String::from_utf8_lossy(segments[r.1].0.path(r.2)), false);
        }
        keep(&mut ranked, k);
        (ranked.iter().map(|&(_, n, id)| self.full(segments[n].0, id)).collect(), df, total)
    }

    /// Up to `cap` files that use `name`, files named after it or its owner first, and how many use it in total.
    /// `None` when the index does not hold names like this one.
    pub fn files_with_symbol(&self, name: &str, owner: Option<&str>, cap: usize) -> Option<(Vec<PathBuf>, usize)> {
        let term_of = |name: &str| {
            let mut term = String::new();
            each_term(name.as_bytes(), &mut String::new(), |t, compound| {
                if compound || term.is_empty() {
                    term = t.to_string();
                }
            });
            (!term.is_empty()).then(|| hash(CONTENT, &term))
        };
        let wanted = term_of(name)?;
        let mut found: Vec<(u8, PathBuf)> = Vec::new();
        for (seg, tombs) in self.segments() {
            let (a, b) = seg.range(&self.prefix);
            let with_owner = owner.and_then(term_of).map(|t| seg.postings(t)).unwrap_or_default();
            for id in seg.postings(wanted) {
                if id >= a && id < b && tombs.binary_search(&id).is_err() {
                    let path = self.full(seg, id);
                    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                    let named = stem == name || owner.is_some_and(|o| stem == o);
                    let rank = if named { 0 } else { 1 + u8::from(with_owner.binary_search(&id).is_err()) };
                    found.push((rank, path));
                }
            }
        }
        let total = found.len();
        found.sort_unstable();
        found.truncate(cap);
        Some((found.into_iter().map(|f| f.1).collect(), total))
    }
}

/// Seconds a build took, for the CLI.
pub fn timed(root: &Path, force: bool) -> io::Result<(Report, f32)> {
    let t = Instant::now();
    build(root, force).map(|r| (r, t.elapsed().as_secs_f32()))
}

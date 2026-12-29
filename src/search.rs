//! Ranked keyword search over files and the strongest distinct passages in each.
use crate::defs::{body_end, body_within, clip, defined_name, enclosing};
use crate::files::{self, read_text};
use crate::index::Index;
use crate::mask::{Family, family, mask};
use crate::text::{
    MAX_TERMS, MAX_WORD, Term, each_term, part_end, part_starts, query_terms, stem, word_ends, word_starts,
};
use aho_corasick::{AhoCorasick, AhoCorasickKind, MatchKind};
use memchr::memmem::Finder;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

const BM25_K1: f32 = 3.0;
const CANDIDATES: usize = 60;
/// Files read per query on an indexed tree. The index knows which words a file has, not how often.
const INDEXED_READS: usize = 1500;
const WINDOW: usize = 30;
/// Functions up to this many lines are shown whole.
const MAX_PLACE: usize = 50;
const MAX_OUTPUT: usize = 1600;
pub const DEFAULT_LIMIT: usize = 8;
pub const MAX_LIMIT: usize = 20;

pub struct Matcher {
    terms: Vec<Term>,
    ac: AhoCorasick,
    letters_only: bool,
    exact_stem: Vec<bool>,
    finders: Vec<(Finder<'static>, u32)>,
}

impl Matcher {
    pub fn new(terms: Vec<Term>) -> Result<Self, String> {
        let ac = AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .match_kind(MatchKind::Standard)
            .kind(Some(AhoCorasickKind::DFA))
            .build(terms.iter().map(|t| &t.text))
            .map_err(|e| e.to_string())?;
        // Bound the number of passes over each block for long queries.
        let finders = if terms.len() <= 24 {
            terms
                .iter()
                .enumerate()
                .map(|(i, term)| {
                    let mut requires = 0;
                    for (j, part) in terms[..i].iter().enumerate() {
                        if term.text.contains(&part.text) {
                            requires |= 1 << j;
                        }
                    }
                    (Finder::new(&term.text).into_owned(), requires)
                })
                .collect()
        } else {
            Vec::new()
        };
        let letters_only = terms.iter().all(|t| t.text.bytes().all(|b| b.is_ascii_lowercase()));
        let exact_stem = terms.iter().map(|t| stem(&t.text) == t.text).collect();
        Ok(Self { terms, ac, finders, letters_only, exact_stem })
    }

    /// Call `f(offset, term)` for every term in `b`, by the same rules as `each_term`.
    fn each(&self, b: &[u8], mut f: impl FnMut(usize, usize)) {
        for m in self.ac.find_overlapping_iter(b) {
            let (s, t) = (m.start(), m.pattern().as_usize());
            if self.matches(b, s, t) {
                f(s, t);
            }
        }
    }

    fn matches(&self, b: &[u8], s: usize, t: usize) -> bool {
        let term = &self.terms[t];
        if term.compound {
            return (s == 0 || !is_word(b[s - 1])) && b.get(s + term.text.len()).is_none_or(|&c| !is_word(c));
        }
        if !part_starts(b, s) {
            return false;
        }
        let part = &b[s..part_end(b, s)];
        if part.len() < term.text.len() || part.len() > MAX_WORD {
            return false;
        }
        // The finder already compared these bytes. Stemming a stem can shorten it again.
        if part.len() == term.text.len() {
            return self.exact_stem[t];
        }
        let mut low = [0u8; MAX_WORD];
        let word = &mut low[..part.len()];
        word.copy_from_slice(part);
        word.make_ascii_lowercase();
        std::str::from_utf8(word).is_ok_and(|p| stem(p) == term.text)
    }

    // Counting needs every overlap, but unlike passage scoring it does not depend on match order.
    fn occurrences(&self, b: &[u8], mut f: impl FnMut(usize, usize)) {
        if self.finders.is_empty() || b.len() < 256 {
            return self.each(b, f);
        }
        const BLOCK: usize = 8192;
        // Look ahead far enough for the longest term. Only the block containing its start counts it.
        let mut folded = [0; BLOCK + MAX_WORD - 1];
        for start in (0..b.len()).step_by(BLOCK) {
            let len = (b.len() - start).min(folded.len());
            let chunk = &mut folded[..len];
            for (dst, src) in chunk.iter_mut().zip(&b[start..start + len]) {
                // Only ASCII letters can turn into lowercase letters when bit 5 is set.
                *dst = if self.letters_only { src | 0x20 } else { src.to_ascii_lowercase() };
            }
            let mut seen = 0u32;
            for (t, (finder, requires)) in self.finders.iter().enumerate() {
                if requires & !seen != 0 {
                    continue;
                }
                let mut from = 0;
                while let Some(offset) = finder.find(&chunk[from..]) {
                    // A compound can contain this literal in the lookahead or inside a word.
                    seen |= 1 << t;
                    let at = from + offset;
                    if at >= BLOCK {
                        break;
                    }
                    if self.matches(b, start + at, t) {
                        f(start + at, t);
                    }
                    from = at + 1;
                }
            }
        }
    }
}

pub fn is_test_path(rel: &str) -> bool {
    let l = rel.to_ascii_lowercase();
    l.split('/').any(|p| {
        matches!(p, "test" | "tests" | "testing" | "spec" | "__tests__" | "testdata" | "fixtures" | "androidtest")
    }) || ["_test.", ".test.", "test.java", "test.kt", "tests.kt", ".spec."].iter().any(|s| l.contains(s))
}

/// Files that repeat common words without explaining code rank lower.
pub fn path_weight(rel: &str, wants_tests: bool) -> f32 {
    let l = rel.to_ascii_lowercase();
    let name = l.rsplit('/').next().unwrap_or(&l);
    let mut w = 1.0;
    if !wants_tests && is_test_path(rel) {
        w *= 0.7;
    }
    let locale = l.contains("/values-") || l.contains("/locales/") || l.contains("/lang/") || l.contains("/i18n/");
    if locale || name.starts_with("changelog") || l.contains("/changelogs/") {
        w *= 0.5;
    }
    match name.rsplit_once('.').map(|x| x.1) {
        Some("md" | "mdx" | "rst" | "adoc") => w * 0.9,
        Some(
            "json" | "jsonl" | "csv" | "tsv" | "xml" | "po" | "pot" | "xlf" | "lsdump" | "txt" | "log" | "patch"
            | "diff" | "html" | "css",
        ) => w * 0.65,
        _ => w,
    }
}

const SECTION: usize = 32 * 1024;
const MAX_SECTIONS: usize = 16;
const PLACE_WEIGHTS: [f32; 3] = [1.0, 0.78, 0.65];

struct Hit {
    /// Keep the section that declares a name even if another section mentions it more often.
    declaration: Option<usize>,
    sections: Vec<[u8; MAX_TERMS]>,
    path: PathBuf,
    rel: String,
    len: usize,
    tf: [u16; MAX_TERMS],
}

// A declaration can lose to dozens of short imports before we even look at the matching lines.
fn declares(buf: &[u8], at: usize, term: &Term, rel: &str) -> bool {
    if at > 0 && is_word(buf[at - 1]) {
        return false;
    }
    let from = at.saturating_sub(400);
    let start = memchr::memrchr(b'\n', &buf[from..at]).map_or(0, |i| from + i + 1);
    if at - start >= 400 {
        return false;
    }
    let slice = &buf[start..buf.len().min(start + 401)];
    let line = &slice[..memchr::memchr(b'\n', slice).unwrap_or(slice.len())];
    let Ok(line) = std::str::from_utf8(line) else { return false };
    defined_name(line, family(rel))
        .is_some_and(|(s, e)| s + start == at && (term.compound || part_end(line.as_bytes(), s) == e))
}

fn count(m: &Matcher, root: &Path, path: &Path, buf: &[u8]) -> Option<Hit> {
    let mut tf = [0u16; MAX_TERMS];
    let mut any = false;
    let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    let mut declaration = None;
    let mut sections = if buf.len() > MAX_SECTIONS * SECTION {
        vec![[0u8; MAX_TERMS]; buf.len().div_ceil(SECTION)]
    } else {
        Vec::new()
    };
    m.occurrences(buf, |at, t| {
        let term = &m.terms[t];
        if declaration.is_none() && (term.compound || m.terms.len() == 1) && declares(buf, at, term, &rel) {
            declaration = Some(at / SECTION);
        }
        if let Some(counts) = sections.get_mut(at / SECTION) {
            counts[t] = counts[t].saturating_add(1);
        }
        tf[t] = tf[t].saturating_add(1);
        any = true;
    });
    if !any {
        m.each(rel.as_bytes(), |_, _| any = true);
    }
    any.then(|| Hit { declaration, sections, path: path.to_path_buf(), rel: rel.into_owned(), len: buf.len(), tf })
}

/// Run `visit` over `paths` on several threads. The flag is true when the deadline cut it short.
pub fn each_path<T: Send>(
    paths: &[PathBuf],
    deadline: Instant,
    new: impl Fn() -> T + Sync,
    visit: impl Fn(&mut T, &Path) + Sync,
) -> (Vec<T>, bool) {
    let (next, late, done) = (AtomicUsize::new(0), AtomicBool::new(false), Mutex::new(Vec::new()));
    let work = || {
        let mut local = new();
        while let Some(p) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
            if Instant::now() > deadline {
                late.store(true, Ordering::Relaxed);
                break;
            }
            visit(&mut local, p);
        }
        if let Ok(mut d) = done.lock() {
            d.push(local);
        }
    };
    if paths.len() <= 1 {
        work();
    } else {
        std::thread::scope(|s| {
            for _ in 1..files::threads().min(paths.len()) {
                s.spawn(work);
            }
            work();
        });
    }
    (done.into_inner().unwrap_or_default(), late.into_inner())
}

#[derive(Debug)]
pub struct Place {
    pub rel: String,
    pub start: usize,
    pub end: usize,
    pub label: Option<String>,
    pub lines: Vec<(usize, String)>,
    pub score: f32,
}

#[derive(Debug)]
pub struct Found {
    pub places: Vec<Place>,
    pub note: String,
}

pub fn search(root: &Path, query: &str, limit: usize, deadline: Instant) -> Result<Found, String> {
    let mut terms = query_terms(query);
    const WEAK: &[&str] = &[
        "whether", "return", "given", "would", "could", "should", "if", "other", "also", "only", "than", "through",
        "must", "may", "such", "both", "each",
    ];
    // Keep short queries literal. Words such as return and if may be the code being sought.
    let useful = |t: &Term| !WEAK.contains(&t.text.as_str());
    if terms.len() > 5 && terms.iter().filter(|t| useful(t)).count() >= 2 {
        terms.retain(useful);
    }
    if terms.is_empty() {
        return Err("query has no searchable words".into());
    }
    let n = terms.len();
    let m = Matcher::new(terms)?;
    let mut note = String::new();
    let visit = |(buf, hits, seen): &mut (Vec<u8>, Vec<Hit>, (usize, usize)), path: &Path| {
        if read_text(path, buf) {
            seen.0 += 1;
            seen.1 += buf.len();
            hits.extend(count(&m, root, path, buf));
        }
    };
    let new = || (Vec::new(), Vec::new(), (0, 0));

    let (parts, late, stats) = if let Some(ix) = Index::covering(root) {
        let (paths, df, total) = ix.candidates(&m.terms, INDEXED_READS);
        note.push_str(&ix.age_note());
        let (parts, late) = each_path(&paths, deadline, new, visit);
        (parts, late, Some((df, total, ix.mean_len())))
    } else {
        let (parts, late) = files::walk(root, files::threads(), Some(deadline), new, visit);
        (parts, late, None)
    };
    let scanned: usize = parts.iter().map(|p| p.2.0).sum();
    let bytes: usize = parts.iter().map(|p| p.2.1).sum();
    let hits: Vec<Hit> = parts.into_iter().flat_map(|p| p.1).collect();
    if late {
        let _ = writeln!(
            note,
            "note: stopped at the time limit after {scanned} files. Pass a narrower root, or run `pawgrep index` on this tree."
        );
    }

    let (df, total, mean) = stats.unwrap_or_else(|| {
        let mut df = vec![0usize; n];
        for h in &hits {
            for (d, &c) in df.iter_mut().zip(&h.tf) {
                *d += usize::from(c > 0);
            }
        }
        (df, scanned, bytes / scanned.max(1))
    });
    let mut idf: Vec<f32> = df
        .iter()
        .map(|&d| {
            let (d, t) = (d as f32, total.max(d) as f32);
            (1.0 + (t - d + 0.5) / (d + 0.5)).ln()
        })
        .collect();
    // A compound already gets votes for its parts.
    for (w, term) in idf.iter_mut().zip(&m.terms) {
        if term.compound {
            *w *= 0.5;
        }
    }
    let all_idf: f32 = idf.iter().sum::<f32>().max(f32::MIN_POSITIVE);
    let mean = mean.max(1) as f32;
    let wants_tests = m.terms.iter().any(|t| matches!(t.text.as_str(), "test" | "spec" | "fixture"));

    // Give every query word a vote at file level, even when it is common in the project.
    let all_weight = n as f32 + all_idf;
    // The larger the tree, the more files match a few words by chance, so matching all of them counts for more.
    let coverage = 0.3 + 0.5 * (((total.max(1) as f32).log10() - 4.0) / 2.0).clamp(0.0, 1.0);
    let mut ranked: Vec<(f32, &Hit)> = hits
        .iter()
        .map(|h| {
            let norm = BM25_K1 * (0.5 + 0.5 * (h.len as f32 / mean).min(200.0));
            let (mut score, mut covered) = (0.0, 0.0);
            let mut in_path = [0.0f32; MAX_TERMS];
            let name_at = h.rel.rfind('/').map_or(0, |i| i + 1);
            m.each(h.rel.as_bytes(), |at, t| {
                in_path[t] = in_path[t].max(if at >= name_at { 2.0 } else { 0.8 });
            });
            for t in 0..n {
                let c = f32::from(h.tf[t]);
                let weight = 1.0 + idf[t];
                score += weight * (in_path[t] + c * (BM25_K1 + 1.0) / (c + norm));
                if c > 0.0 || in_path[t] > 0.0 {
                    covered += weight;
                }
            }
            for block in &h.sections {
                let local = section_score(block, &idf, mean);
                score = score.max(0.75 * local);
            }
            (score * (1.0 - coverage + coverage * covered / all_weight) * path_weight(&h.rel, wants_tests), h)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.rel.cmp(&b.1.rel)));
    // Reserve room beyond the normal cutoff for files that declare an identifier in the query.
    let mut position = 0;
    ranked.retain(|(_, h)| {
        position += 1;
        position <= CANDIDATES || h.declaration.is_some()
    });
    ranked.truncate(2 * CANDIDATES);
    let top = ranked.first().map_or(1.0, |r| r.0).max(f32::MIN_POSITIVE);

    let limit = limit.clamp(1, MAX_LIMIT);
    let mut places = passages(&ranked, &m, &idf, top, all_idf, wants_tests, limit);
    places.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.rel.cmp(&b.rel)));
    places.truncate(limit);
    Ok(Found { places, note })
}

fn section_score(counts: &[u8; MAX_TERMS], idf: &[f32], mean: f32) -> f32 {
    let norm = BM25_K1 * (0.5 + 0.5 * SECTION as f32 / mean);
    counts.iter().zip(idf).map(|(&c, &weight)| (1.0 + weight) * c as f32 * (BM25_K1 + 1.0) / (c as f32 + norm)).sum()
}

// Limit the amount of source we mask and split into lines for a multi-megabyte file.
fn best_sections(h: &Hit, buf: &[u8], m: &Matcher, idf: &[f32]) -> Vec<Place> {
    let mut ranked: Vec<_> = h
        .sections
        .iter()
        .enumerate()
        .filter(|(_, b)| b.iter().any(|&v| v > 0))
        .map(|(i, b)| (section_score(b, idf, SECTION as f32 / 4.0), i))
        .collect();
    ranked.sort_by(|a, b| {
        let declared = |i| h.declaration == Some(i);
        declared(b.1).cmp(&declared(a.1)).then_with(|| b.0.total_cmp(&a.0))
    });
    ranked.truncate(MAX_SECTIONS);
    if ranked.is_empty() {
        // Small files need just one pass. A path-only match points at the beginning.
        ranked.push((0.0, 0));
    }
    ranked.sort_unstable_by_key(|r| r.1);
    let mut out = Vec::new();
    let mut offset = 0;
    let mut previous_end = 0;
    let mut file_score = 0.0f32;
    let mut lines = 0;
    for (_, i) in ranked {
        // Include complete lines across section boundaries. Adjacent sections can share a match.
        let start = (i * SECTION).min(buf.len());
        let end = if h.sections.is_empty() { buf.len() } else { ((i + 1) * SECTION).min(buf.len()) };
        let start = memchr::memrchr(b'\n', &buf[..start]).map_or(0, |i| i + 1);
        // A single long line can fill several sections. Score each distinct slice once.
        let end = if end < previous_end {
            previous_end
        } else {
            memchr::memchr(b'\n', &buf[end..]).map_or(buf.len(), |i| end + i + 1)
        };
        if start == end || start == offset && end == previous_end {
            continue;
        }
        previous_end = end;
        lines += memchr::memchr_iter(b'\n', &buf[offset..start]).count();
        offset = start;
        let (places, context) = passage(m, idf, &crate::text::source(&buf[start..end]), &h.rel);
        file_score = file_score.max(context);
        for mut p in places {
            p.start += lines;
            p.end += lines;
            for (n, _) in &mut p.lines {
                *n += lines;
            }
            out.push(p);
        }
    }

    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut unique: Vec<Place> = Vec::with_capacity(PLACE_WEIGHTS.len());
    for mut p in out {
        p.score += file_score;
        if unique.iter().all(|q| q.end < p.start || p.end < q.start) {
            unique.push(p);
            if unique.len() == PLACE_WEIGHTS.len() {
                break;
            }
        }
    }
    unique
}

fn filename_terms(m: &Matcher, rel: &str) -> u32 {
    let mut context = 0;
    m.each(rel.rsplit('/').next().unwrap_or(rel).as_bytes(), |_, t| context |= 1 << t);
    context
}

// Maximise each positive term in passage in the same order, even if the file changed since the scan.
fn passage_ceiling(idf: &[f32], all: f32, context: u32) -> f32 {
    let other: f32 = idf.iter().enumerate().filter(|(i, _)| context & (1 << i) == 0).map(|(_, w)| *w).sum();
    let mut bonus = 0.0;
    if (context.count_ones() as usize) < idf.len() {
        bonus = 0.8 * other + 1.2 * other;
        if idf.len() >= 3 {
            bonus += 3.0 * all;
        }
    }
    let line = all + 0.75 * all + 0.18 * all + 0.25 * all + other * (3.0 + 0.25 * idf.len() as f32) + bonus;
    0.22 * line + (0.65 * all + 0.4 * all)
}

/// Score the leading files independently. Keep their order for tied results.
fn passages(
    ranked: &[(f32, &Hit)],
    m: &Matcher,
    idf: &[f32],
    top: f32,
    all_idf: f32,
    wants_tests: bool,
    limit: usize,
) -> Vec<Place> {
    let best = Mutex::new([0.0f32; MAX_LIMIT]);
    let next = AtomicUsize::new(0);
    let work = || {
        let mut buf = Vec::new();
        let mut places = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(&(score, h)) = ranked.get(i) else { break };
            let path = path_weight(&h.rel, wants_tests);
            let floor = best.lock().unwrap()[limit - 1];
            // Ties depend on the path. Later places only get smaller weights.
            if floor > 0.0
                && score / top + passage_ceiling(idf, all_idf, filename_terms(m, &h.rel)) / all_idf * path < floor
            {
                continue;
            }
            if !read_text(&h.path, &mut buf) {
                continue;
            }
            for (j, mut p) in best_sections(h, &buf, m, idf).into_iter().enumerate() {
                debug_assert!(p.score <= passage_ceiling(idf, all_idf, filename_terms(m, &h.rel)));
                p.score = (score / top + p.score / all_idf * path) * PLACE_WEIGHTS[j];
                if p.score > floor {
                    let mut best = best.lock().unwrap();
                    if p.score > best[limit - 1] {
                        best[limit - 1] = p.score;
                        best[..limit].sort_unstable_by(|a, b| b.total_cmp(a));
                    }
                }
                places.push((i, p));
            }
        }
        places
    };
    let bytes = ranked.iter().map(|(_, h)| h.len).sum::<usize>();
    // A dense file needs one slice per line. Limit peak memory and avoid starting workers for small lists.
    let threads = files::threads().min(6).min(bytes / 128_000 + 1).min(ranked.len());
    let mut places = std::thread::scope(|s| {
        let workers: Vec<_> = (1..threads).map(|_| s.spawn(work)).collect();
        let mut places = work();
        for worker in workers {
            places.extend(worker.join().unwrap());
        }
        places
    });
    places.sort_unstable_by_key(|p| p.0);
    places.into_iter().map(|(_, p)| p).collect()
}

/// Marks import lines, including lists that span lines. Imports repeat names and say nothing about where work happens.
pub fn import_lines(code: &[&str]) -> Vec<bool> {
    // Open brackets of the current import, and how many lines it may still take if they never close.
    let (mut depth, mut left) = (0i32, 0);
    code.iter()
        .map(|line| {
            let l = line.trim_ascii_start().trim_start();
            if depth <= 0 || left == 0 {
                (depth, left) = (0, 300);
                let starts = ["import ", "from ", "use ", "pub use ", "using ", "package ", "#include"]
                    .iter()
                    .any(|k| l.starts_with(k));
                if !starts {
                    return false;
                }
            }
            left -= 1;
            // `package a {` in Scala opens a block of code, not a list of names.
            if l.starts_with("package ") {
                return true;
            }
            for c in l.bytes() {
                depth += i32::from(matches!(c, b'(' | b'{')) - i32::from(matches!(c, b')' | b'}'));
            }
            true
        })
        .collect()
}

/// Score each matching line with its nearby hits and the start of its function body.
/// Return file-wide evidence separately so it cannot change the order within a file.
/// The lines worth reading around a match: the whole function when it is short, or else the part near the match.
fn extent(code: &[&str], at: usize, label: Option<usize>, fam: Family) -> (usize, usize) {
    if let Some(l) = label {
        // A comment above a function is labelled with the function, and belongs to what is worth reading.
        let from = l.min(at);
        if let Some(close) = body_within(code, l, fam, MAX_PLACE)
            && close >= at
            && close - from < MAX_PLACE
        {
            return (from, close);
        }
    }
    let first = at.saturating_sub(10).max(label.filter(|&l| l <= at).unwrap_or(0));
    (first, (first + WINDOW).min(code.len() - 1).max(at))
}

fn passage(m: &Matcher, idf: &[f32], text: &str, rel: &str) -> (Vec<Place>, f32) {
    let (fam, masked) = (family(rel), mask(text, rel));
    let mut code = Vec::with_capacity(memchr::memchr_iter(b'\n', masked.as_bytes()).count() + 1);
    code.extend(masked.lines());
    let base = masked.as_ptr() as usize;
    let original = |i: usize| {
        let start = code[i].as_ptr() as usize - base;
        text[start..].lines().next().unwrap_or_default()
    };
    // Block matching visits terms out of order. Combine them before scoring lines in source order.
    let mut by_line = vec![0u32; code.len()];
    m.occurrences(text.as_bytes(), |at, t| {
        let line = code.partition_point(|l| l.as_ptr() as usize <= base + at) - 1;
        by_line[line] |= 1 << t;
    });
    let mut hits: Vec<_> = by_line.into_iter().enumerate().filter(|&(_, terms)| terms != 0).collect();
    let Some(&(last, _)) = hits.last() else {
        let empty = Place {
            rel: rel.to_string(),
            start: 1,
            end: code.len().clamp(1, WINDOW),
            label: None,
            lines: Vec::new(),
            score: 0.0,
        };
        return (vec![empty], 0.0);
    };
    let imports = import_lines(&code[..=last]);
    let import_only = hits.iter().all(|&(l, _)| imports[l]);
    if !import_only {
        hits.retain(|&(l, _)| !imports[l]);
    }
    let weight = |mut terms: u32| {
        let mut sum = 0.0;
        while terms != 0 {
            sum += idf[terms.trailing_zeros() as usize];
            terms &= terms - 1;
        }
        sum
    };
    let mut ranked = Vec::with_capacity(hits.len());
    let mut peak = 0.0f32;
    let mut all_names = 0u32;
    let context = filename_terms(m, rel);
    let mut scratch = String::new();
    const RADIUS: usize = 48;
    let mut start = 0;
    let mut end = 0;
    for (i, &(l, mask)) in hits.iter().enumerate() {
        while end < hits.len() && hits[end].0 <= l + RADIUS {
            end += 1;
        }
        while hits[start].0 + RADIUS < l {
            start += 1;
        }
        // A word earns credit on its first and second matching lines only.
        let mut terms = 0;
        let mut repeated = 0;
        let mut nearby = 0;
        for &(line, bits) in &hits[start..end] {
            if line.abs_diff(l) <= 4 {
                nearby |= bits;
            }
            repeated |= terms & bits;
            terms |= bits;
        }
        let mut names = 0;
        let mut name_coverage = 0.0;
        let mut func = false;
        let mut exact = false;
        if let Some((s, e)) = defined_name(code[l], fam) {
            m.each(&code[l].as_bytes()[s..e], |_, t| names |= 1 << t);
            exact = m.terms.iter().any(|t| t.text.eq_ignore_ascii_case(&code[l][s..e]));
            func = code[l][e..].trim_start().starts_with(['(', '<']);
            if func && names & !context != 0 {
                // Prefer a query that describes the whole name over one matching a single part.
                let mut parts = 0;
                each_term(&code[l].as_bytes()[s..e], &mut scratch, |_, compound| parts += u32::from(!compound));
                name_coverage = (names.count_ones() as f32 / parts.max(1) as f32).min(1.0);
            }
        }
        peak = peak.max(weight(mask));
        all_names |= names;
        // A file name gives context. Its words alone cannot distinguish functions in that file.
        let mut bonus = 0.0;
        if func && names & !context != 0 {
            let close = body_end(&code[..code.len().min(l + 20)], l, fam);
            let mut seen = 0;
            let mut repeated = 0;
            let mut three_lines = 0;
            for &(_, bits) in hits[i + 1..end].iter().take_while(|(at, _)| *at <= close) {
                three_lines |= repeated & bits;
                repeated |= seen & bits;
                seen |= bits;
            }
            bonus = 0.8 * weight(seen & !context) + 1.2 * weight(three_lines & !context);
            // A short name is useful when several words in its body corroborate it.
            if exact && seen.count_ones() >= 3 {
                bonus += 3.0 * weight(names);
            }
        }
        let score = weight(terms | context)
            + 0.75 * weight(nearby)
            + 0.18 * weight(repeated)
            + 0.25 * weight(mask)
            + weight(names & !context)
                * (if func { 1.0 + 2.0 * name_coverage } else { 0.25 } + 0.25 * names.count_ones() as f32)
            + bonus;
        ranked.push((score, l));
    }
    let mut out: Vec<Place> = Vec::with_capacity(PLACE_WEIGHTS.len());
    for _ in 0..PLACE_WEIGHTS.len() {
        let Some(&(score, at)) = ranked
            .iter()
            .rev()
            .filter(|&&(_, at)| out.iter().all(|p| at + 1 < p.start || at >= p.end))
            .max_by(|a, b| a.0.total_cmp(&b.0))
        else {
            break;
        };
        let label = enclosing(&code, at, fam);
        let (first, last) = if import_only { (at, at) } else { extent(&code, at, label, fam) };
        out.push(Place {
            rel: rel.to_string(),
            start: first + 1,
            end: last + 1,
            label: label.filter(|&l| l != at || first == at).map(|l| {
                if l != at
                    && let Some((s, e)) = defined_name(code[l], fam)
                {
                    return code[l][s..e].to_string();
                }
                clip(original(l).trim(), 110).trim_end_matches('{').trim_end().to_string()
            }),
            lines: if label == Some(at) && first == at {
                Vec::new()
            } else {
                vec![(at + 1, clip(original(at).trim(), 95).trim_end().to_string())]
            },
            score: 0.22 * score,
        });
    }
    (out, if import_only { 0.0 } else { 0.65 * peak + 0.4 * weight(all_names) })
}

/// Compact text for a model. Drops detail before it drops places.
pub fn render(found: &Found) -> String {
    let mut out = found.note.clone();
    if found.places.is_empty() {
        out.push_str("no matches");
        return out;
    }
    let budget = MAX_OUTPUT * found.places.len().max(DEFAULT_LIMIT) / DEFAULT_LIMIT;
    for p in &found.places {
        let _ = write!(out, "{}:{}-{}", p.rel, p.start, p.end);
        if out.len() < budget {
            if let Some(l) = &p.label {
                let _ = write!(out, " {l}");
            }
            for (n, l) in &p.lines {
                let _ = write!(out, "\n  {n}: {l}");
            }
        }
        out.push('\n');
    }
    out.truncate(out.trim_end().len());
    out
}

/// Path terms, kept apart from content terms in the index.
pub fn path_terms(rel: &str, buf: &mut String, f: impl FnMut(&str, bool)) {
    each_term(rel.as_bytes(), buf, f);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visits_each_candidate_once_and_honors_the_deadline() {
        let paths = [PathBuf::from("a"), PathBuf::from("b")];
        let count = |paths: &[PathBuf], deadline| {
            let (parts, late) = each_path(paths, deadline, || 0, |n, _| *n += 1);
            (parts.into_iter().sum::<usize>(), late)
        };
        let now = Instant::now();
        let later = now + std::time::Duration::from_secs(5);
        assert_eq!(count(&[], now), (0, false));
        assert_eq!(count(&paths[..1], later), (1, false));
        assert_eq!(count(&paths, later), (2, false));
        assert_eq!(count(&paths[..1], now), (0, true));
    }

    #[test]
    fn rewards_terms_together_and_in_definition_names() {
        let m = Matcher::new(query_terms("parse message")).unwrap();
        let rank = |text| passage(&m, &[1.0, 1.0], text, "lib.rs").0.remove(0);
        let apart = rank("parse();\nmessage();");
        let together = rank("parse_message();");
        let definition = rank("fn parse_message() {}");
        assert!(apart.score < together.score && together.score < definition.score);
        assert!(definition.lines.is_empty());
        assert_eq!(definition.label.as_deref(), Some("fn parse_message() {}"));

        let p = rank("fn handle(input: String) {\n    parse();\n    parse_message();\n}");
        assert_eq!(p.label.as_deref(), Some("handle"));
        assert_eq!(p.lines, [(3, "parse_message();".to_string())]);
    }

    #[test]
    fn exact_matches_still_need_the_same_stem() {
        let m = Matcher::new(query_terms("playinged")).unwrap();
        let mut hits = Vec::new();
        m.each(b"playing playinged", |at, _| hits.push(at));
        assert_eq!(hits, [8]);
    }

    #[test]
    fn prefers_a_function_whose_whole_name_matches() {
        let m = Matcher::new(query_terms("parse message")).unwrap();
        let text = "fn parse_message_header() {}\nfn parse_message() {}";
        let places = passage(&m, &[1.0, 1.0], text, "lib.rs").0;
        assert_eq!(places[0].start, 2);
    }

    #[test]
    fn prefers_nearby_matches_within_the_same_window() {
        let m = Matcher::new(query_terms("parse message")).unwrap();
        let text = "parse();\n\n\n\n\n\nmessage();\nparse();";
        let places = passage(&m, &[1.0, 1.0], text, "lib.rs").0;
        assert_eq!(places[0].lines[0].0, 7);
    }

    #[test]
    fn block_counts_agree_with_overlapping_matches() {
        fn check(m: &Matcher, input: &[u8]) {
            let mut expected = Vec::new();
            let mut actual = Vec::new();
            m.each(input, |at, t| expected.push((at, t)));
            m.occurrences(input, |at, t| actual.push((at, t)));
            expected.sort_unstable();
            actual.sort_unstable();
            assert_eq!(actual, expected);
        }

        let query = format!("HTTPServer resolve żółw fooFoo {}", "x".repeat(MAX_WORD));
        let m = Matcher::new(query_terms(&query)).unwrap();
        assert!(!m.finders.is_empty());
        for offset in 0..=MAX_WORD {
            let mut input = vec![b' '; 8192 - offset];
            input.extend_from_slice(
                format!("{} HTTPServer resolving Żółw żółw fooFoo foofoo", "X".repeat(MAX_WORD)).as_bytes(),
            );
            input.resize(16_383, b' ');
            input.extend_from_slice(b"resolvers FooFoo foo_foo\xff");
            check(&m, &input);
        }
        let mut input = vec![b' '; 8191];
        input.extend_from_slice(b"HTTPServer");
        check(&m, &input);

        let mut seed = 42u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) as usize
        };
        let words = [
            "\u{feff}",
            "“",
            "…",
            "\u{200d}",
            " fooFoo ",
            "id",
            "HTTPServer",
            "żółw",
            "resolving",
            "foo_foo",
            "sha256",
            "HTTP",
            "\n",
        ];
        for query in [
            "fooFoo HTTPServer httpserver resolve id",
            "fooFoo HTTPServer resolve id żółw foo_foo sha256",
            "fooFoo HTTPServer resolve id aa bb cc dd ee ff gg hh ii jj kk ll mm nn oo pp qq",
        ] {
            let m = Matcher::new(query_terms(query)).unwrap();
            assert!(!m.finders.is_empty());
            for _ in 0..32 {
                let mut input = Vec::new();
                let len = random() % 24_576;
                while input.len() < len {
                    if random() & 1 == 0 {
                        input.push(random() as u8);
                    } else {
                        input.extend_from_slice(words[random() % words.len()].as_bytes());
                    }
                }
                check(&m, &input);
            }
        }
    }

    #[test]
    fn passage_combines_terms_in_source_order_before_filtering_imports() {
        let m = Matcher::new(query_terms("parse message")).unwrap();
        let text = format!("\u{2003}import parse.message\nmessage()\nparse_message()\n{}parse()", " ".repeat(8192));
        let p = passage(&m, &[1., 1.], &text, "x.kt").0.remove(0);
        assert_eq!(p.lines, [(3, "parse_message()".to_owned())]);
    }

    #[test]
    fn passage_shows_original_lines_after_masking() {
        let m = Matcher::new(query_terms("target")).unwrap();
        let text = "// żółw\r\nfn show() {\r\n    emit(\"target\"); // comment\r\n}\r\n";
        let p = passage(&m, &[1.0], text, "x.rs").0.remove(0);
        assert_eq!(p.label.as_deref(), Some("show"));
        assert_eq!(p.lines, [(3, "emit(\"target\"); // comment".to_string())]);
    }

    #[test]
    fn passage_ceiling_covers_name_and_body_bonuses() {
        let text = "fn parse() {\n parse(message, bytes);\n parse(message, bytes);\n parse(message, bytes);\n}";
        for query in ["parse", "parse message", "parse message bytes"] {
            let m = Matcher::new(query_terms(query)).unwrap();
            let idf = &[0.2, 1.1, 3.7][..m.terms.len()];
            for rel in ["lib.rs", "parse.rs", "parse_message_bytes.rs"] {
                let (places, file) = passage(&m, idf, text, rel);
                let bound = passage_ceiling(idf, idf.iter().sum(), filename_terms(&m, rel));
                assert!(places[0].score + file <= bound);
            }
        }
    }

    #[test]
    fn matching_method_beats_a_repeated_type() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("TaskRunner.cpp"), "void TaskRunner::run() {}\n".repeat(100)).unwrap();
        std::fs::write(
            root.path().join("Policy.cpp"),
            "void Policy::chooseRetryDelayForFailure() {\n    updatePendingFailure();\n}\n",
        )
        .unwrap();
        let found = search(
            root.path(),
            "TaskRunner choose retry delay for pending failure",
            1,
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(found.places[0].rel, "Policy.cpp");
    }

    #[test]
    fn declarations_survive_the_file_cutoff() {
        let root = tempfile::tempdir().unwrap();
        for i in 0..CANDIDATES {
            std::fs::write(root.path().join(format!("f{i}.kt")), "import app.UserProfile\n").unwrap();
        }
        let declaration = format!("class UserProfile {{\n    // {}\n}}\n", "padding ".repeat(25));
        std::fs::write(root.path().join("model.kt"), declaration).unwrap();
        let found = search(root.path(), "UserProfile", 1, Instant::now() + std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(found.places[0].rel, "model.kt");
        assert_eq!(found.places[0].start, 1);
    }

    #[test]
    fn sections_sharing_a_long_line_keep_their_distinct_hits() {
        let m = Matcher::new(query_terms("token")).unwrap();
        let mut text = "fn token() {}\n".to_owned();
        text.push_str(&"token ".repeat(SECTION));
        text.push_str("\nfn token() {}\n");
        text.push_str(&"\n".repeat(SECTION * MAX_SECTIONS));
        let hit = count(&m, Path::new("."), Path::new("x.rs"), text.as_bytes()).unwrap();
        let places = best_sections(&hit, text.as_bytes(), &m, &[1.]);
        assert_eq!(places.iter().map(|p| p.start).collect::<Vec<_>>(), [1, 3, 2]);
    }

    #[test]
    fn sections_preserve_line_numbers_and_distinct_places() {
        let m = Matcher::new(query_terms("parse message")).unwrap();
        let mut text = "\n".repeat(SECTION * MAX_SECTIONS - 5);
        text.push_str("fn parse_message() {}\n");
        text.push_str(&"\n".repeat(2 * SECTION));
        text.push_str("fn handle() {\n    parse_message();\n}\n");
        let hit = count(&m, Path::new("."), Path::new("x.rs"), text.as_bytes()).unwrap();
        let places = best_sections(&hit, text.as_bytes(), &m, &[1., 1.]);
        assert_eq!(places.len(), 2);
        assert_eq!(places[0].start, SECTION * MAX_SECTIONS - 4);
        assert_eq!(places[1].lines[0].0, SECTION * (MAX_SECTIONS + 2) - 2);
    }
}

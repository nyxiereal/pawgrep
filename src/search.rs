//! Ranked keyword search: BM25 over whole files, then the best passage inside each leading file.
use crate::defs::{clip, defined_name, enclosing};
use crate::files::{self, read_text};
use crate::index::Index;
use crate::mask::{family, mask};
use crate::text::{MAX_TERMS, MAX_WORD, Term, each_term, is_word, part_end, part_starts, query_terms, stem};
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
const MAX_OUTPUT: usize = 1600;
pub const DEFAULT_LIMIT: usize = 5;
pub const MAX_LIMIT: usize = 20;

pub struct Matcher {
    terms: Vec<Term>,
    ac: AhoCorasick,
    finders: Vec<Finder<'static>>,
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
        let finders = if terms.len() <= 12 {
            terms.iter().map(|t| Finder::new(&t.text).into_owned()).collect()
        } else {
            Vec::new()
        };
        Ok(Self { terms, ac, finders })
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
        if part.len() > MAX_WORD {
            return false;
        }
        let mut low = [0u8; MAX_WORD];
        let word = &mut low[..part.len()];
        word.copy_from_slice(part);
        word.make_ascii_lowercase();
        std::str::from_utf8(word).is_ok_and(|p| stem(p) == term.text)
    }

    // Counting needs every overlap, but unlike passage scoring it does not depend on match order.
    fn occurrences(&self, b: &[u8], mut f: impl FnMut(usize)) {
        if self.finders.is_empty() || b.len() < 256 {
            return self.each(b, |_, t| f(t));
        }
        const BLOCK: usize = 8192;
        // Look ahead far enough for the longest term. Only the block containing its start counts it.
        let mut folded = [0; BLOCK + MAX_WORD - 1];
        for start in (0..b.len()).step_by(BLOCK) {
            let len = (b.len() - start).min(folded.len());
            let chunk = &mut folded[..len];
            for (dst, src) in chunk.iter_mut().zip(&b[start..start + len]) {
                *dst = src.to_ascii_lowercase();
            }
            for (t, finder) in self.finders.iter().enumerate() {
                let mut from = 0;
                while let Some(offset) = finder.find(&chunk[from..]) {
                    let at = from + offset;
                    if at >= BLOCK {
                        break;
                    }
                    if self.matches(b, start + at, t) {
                        f(t);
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

struct Hit {
    path: PathBuf,
    rel: String,
    len: usize,
    tf: [u16; MAX_TERMS],
}

fn count(m: &Matcher, root: &Path, path: &Path, buf: &[u8]) -> Option<Hit> {
    let mut tf = [0u16; MAX_TERMS];
    let mut any = false;
    m.occurrences(buf, |t| {
        tf[t] = tf[t].saturating_add(1);
        any = true;
    });
    let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    if !any {
        m.each(rel.as_bytes(), |_, _| any = true);
    }
    any.then(|| Hit { path: path.to_path_buf(), rel: rel.into_owned(), len: buf.len(), tf })
}

/// Run `visit` over `paths` on several threads. The flag is true when the deadline cut it short.
pub fn each_path<T: Send>(
    paths: &[PathBuf],
    deadline: Instant,
    new: impl Fn() -> T + Sync,
    visit: impl Fn(&mut T, &Path) + Sync,
) -> (Vec<T>, bool) {
    let (next, late, done) = (AtomicUsize::new(0), AtomicBool::new(false), Mutex::new(Vec::new()));
    std::thread::scope(|s| {
        for _ in 0..files::threads().min(paths.len().max(1)) {
            s.spawn(|| {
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
            });
        }
    });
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
    let terms = query_terms(query);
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
    let idf: Vec<f32> = df
        .iter()
        .map(|&d| {
            let (d, t) = (d as f32, total.max(d) as f32);
            (1.0 + (t - d + 0.5) / (d + 0.5)).ln()
        })
        .collect();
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
            let norm = BM25_K1 * (0.5 + 0.5 * h.len as f32 / mean);
            let (mut score, mut covered) = (0.0, 0.0);
            let mut in_path = [0.0f32; MAX_TERMS];
            let name_at = h.rel.rfind('/').map_or(0, |i| i + 1);
            m.each(h.rel.as_bytes(), |at, t| {
                in_path[t] = in_path[t].max(if at >= name_at { 1.6 } else { 0.8 });
            });
            for t in 0..n {
                let c = f32::from(h.tf[t]);
                let weight = 1.0 + idf[t];
                score += weight * (in_path[t] + c * (BM25_K1 + 1.0) / (c + norm));
                if c > 0.0 || in_path[t] > 0.0 {
                    covered += weight;
                }
            }
            (score * (1.0 - coverage + coverage * covered / all_weight) * path_weight(&h.rel, wants_tests), h)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.rel.cmp(&b.1.rel)));
    ranked.truncate(CANDIDATES);
    let top = ranked.first().map_or(1.0, |r| r.0).max(f32::MIN_POSITIVE);

    let mut places = passages(&ranked, &m, &idf, top, all_idf, wants_tests);
    places.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.rel.cmp(&b.rel)));
    places.truncate(limit.clamp(1, MAX_LIMIT));
    Ok(Found { places, note })
}

/// Score the leading files independently. Keep their order for tied results.
fn passages(ranked: &[(f32, &Hit)], m: &Matcher, idf: &[f32], top: f32, all_idf: f32, wants_tests: bool) -> Vec<Place> {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut buf = Vec::new();
        let mut places = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(&(score, h)) = ranked.get(i) else { break };
            if !read_text(&h.path, &mut buf) {
                continue;
            }
            let mut p = passage(m, idf, &crate::text::source(&buf), &h.rel);
            p.score = score / top + p.score / all_idf * path_weight(&h.rel, wants_tests);
            p.rel.clone_from(&h.rel);
            places.push((i, p));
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
            let l = line.trim_start();
            let starts = ["import ", "from ", "use ", "pub use ", "using ", "package ", "#include"]
                .iter()
                .any(|k| l.starts_with(k));
            if depth <= 0 || left == 0 {
                (depth, left) = (0, 300);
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

/// The window of lines that covers the most query weight.
fn passage(m: &Matcher, idf: &[f32], text: &str, rel: &str) -> Place {
    let (fam, masked) = (family(rel), mask(text, rel));
    let mut code = Vec::with_capacity(memchr::memchr_iter(b'\n', masked.as_bytes()).count() + 1);
    code.extend(masked.lines());
    let imports = import_lines(&code);
    let base = masked.as_ptr() as usize;
    // Masking preserves byte offsets, including newlines.
    let original = |i: usize| {
        let start = code[i].as_ptr() as usize - base;
        text[start..].lines().next().unwrap_or_default()
    };
    // Each term counts once per line. Import lines only count when nothing else matches.
    let (mut hits, mut imported) = (Vec::<(usize, usize)>::new(), Vec::new());
    let (mut at_line, mut seen) = (usize::MAX, 0u32);
    m.each(text.as_bytes(), |at, t| {
        let line = code.partition_point(|l| l.as_ptr() as usize <= base + at) - 1;
        if line != at_line {
            (at_line, seen) = (line, 0);
        }
        if seen & (1 << t) == 0 {
            seen |= 1 << t;
            if imports[line] { imported.push((line, t)) } else { hits.push((line, t)) }
        }
    });
    if hits.is_empty() {
        hits = imported;
    }
    // Hits arrive in line order, so each line is checked for a definition once.
    let (mut checked, mut in_name) = (usize::MAX, [false; MAX_TERMS]);
    let names: Vec<bool> = hits
        .iter()
        .map(|&(l, t)| {
            if checked != l {
                (checked, in_name) = (l, [false; MAX_TERMS]);
                if let Some((s, e)) = defined_name(code[l], fam) {
                    m.each(&code[l].as_bytes()[s..e], |_, x| in_name[x] = true);
                }
            }
            in_name[t]
        })
        .collect();

    // Count each term once across all definition names, and once on the strongest line.
    let (mut line_score, mut peak) = (0.0, 0.0f32);
    let mut defined = 0u32;
    let mut definition_score = 0.0;
    let mut counts = vec![0u32; idf.len()];
    let mut named = vec![0u32; idf.len()];
    let (mut best, mut span) = (0.0f32, (0, 0));
    let mut lo = 0;
    for hi in 0..hits.len() {
        let (line, t) = hits[hi];
        if names[hi] && defined & (1 << t) == 0 {
            defined |= 1 << t;
            definition_score += idf[t];
        }
        line_score += idf[t];
        counts[t] += 1;
        named[t] += u32::from(names[hi]);
        if hits.get(hi + 1).is_some_and(|h| h.0 == line) {
            continue;
        }
        peak = peak.max(line_score);
        line_score = 0.0;
        while hits[lo].0 + WINDOW <= line {
            counts[hits[lo].1] -= 1;
            named[hits[lo].1] -= u32::from(names[lo]);
            lo += 1;
        }
        let s: f32 = (0..idf.len())
            .filter(|&i| counts[i] > 0)
            .map(|i| idf[i] * (1.0 + 0.15 * (counts[i] as f32).ln() + if named[i] > 0 { 0.6 } else { 0.0 }))
            .sum();
        if s > best {
            (best, span) = (s, (lo, hi));
        }
    }
    let empty = Place {
        rel: String::new(),
        start: 1,
        end: code.len().clamp(1, WINDOW),
        label: None,
        lines: Vec::new(),
        score: 0.0,
    };
    if hits.is_empty() {
        return empty;
    }
    let (first, last) = (hits[span.0].0, hits[span.1].0);

    // Each term already occurs at most once per line.
    let mut strongest = 0.0;
    let mut at = first;
    for group in hits[span.0..=span.1].chunk_by(|a, b| a.0 == b.0) {
        let weight = group.iter().map(|&(_, t)| idf[t]).sum::<f32>();
        if weight > strongest {
            (strongest, at) = (weight, group[0].0);
        }
    }
    let label = enclosing(&code, at, fam);
    let shown = if label == Some(at) {
        Vec::new()
    } else {
        vec![(at + 1, clip(original(at).trim(), 110).trim_end().to_string())]
    };
    Place {
        start: first + 1,
        end: last + 1,
        label: label.map(|l| {
            if l != at
                && let Some((s, e)) = defined_name(code[l], fam)
            {
                return code[l][s..e].to_string();
            }
            clip(original(l).trim(), 110).trim_end_matches('{').trim_end().to_string()
        }),
        lines: shown,
        score: 0.5 * best + 0.6 * peak + 0.4 * definition_score,
        ..empty
    }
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
    fn rewards_terms_together_and_in_definition_names() {
        let m = Matcher::new(query_terms("parse message")).unwrap();
        let rank = |text| passage(&m, &[1.0, 1.0], text, "lib.rs");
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
    fn block_counts_agree_with_overlapping_matches() {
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
            let mut expected = [0; MAX_TERMS];
            let mut actual = [0; MAX_TERMS];
            m.each(&input, |_, t| expected[t] += 1);
            m.occurrences(&input, |t| actual[t] += 1);
            assert_eq!(actual, expected, "offset {offset}");
        }
    }

    #[test]
    fn passage_shows_original_lines_after_masking() {
        let m = Matcher::new(query_terms("target")).unwrap();
        let text = "// żółw\r\nfn show() {\r\n    emit(\"target\"); // comment\r\n}\r\n";
        let p = passage(&m, &[1.0], text, "x.rs");
        assert_eq!(p.label.as_deref(), Some("show"));
        assert_eq!(p.lines, [(3, "emit(\"target\"); // comment".to_string())]);
    }
}

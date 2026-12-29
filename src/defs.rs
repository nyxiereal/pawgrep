//! Finding where a symbol is defined, using line shape instead of a parser per language.
use crate::files::{self, read_text};
use crate::index::Index;
use crate::text::is_word;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

const KEYWORDS: &[&str] = &[
    "fn",
    "func",
    "fun",
    "function",
    "def",
    "class",
    "struct",
    "enum",
    "trait",
    "interface",
    "object",
    "type",
    "typedef",
    "module",
    "mod",
    "macro",
    "macro_rules",
    "record",
    "union",
    "namespace",
    "protocol",
    "extension",
    "typealias",
    "annotation",
    "defmodule",
    "defp",
    "sub",
    "proc",
    "procedure",
    "package",
    "message",
    "service",
    "actor",
    "extend",
];
const BINDINGS: &[&str] = &["const", "static", "val", "var", "let", "final", "local", "constexpr", "export"];
const NOT_TYPES: &[&str] = &[
    "return",
    "new",
    "else",
    "throw",
    "case",
    "goto",
    "delete",
    "await",
    "if",
    "in",
    "is",
    "as",
    "and",
    "or",
    "not",
    "while",
    "for",
    "switch",
    "yield",
    "import",
    "from",
    "use",
    "using",
    "include",
    "require",
    "assert",
    "raise",
    "echo",
    "do",
    "when",
    "match",
    "print",
    "co_return",
    "typeof",
    "sizeof",
    "catch",
];
/// Keywords C also uses in front of a type name, as in `struct foo *bar(void)`.
const TYPE_KEYWORDS: &[&str] = &["struct", "enum", "union", "class"];
const AFTER_TYPE: &[&str] = &["where", "extends", "final", "implements", "with", "derives", "permits", "sealed"];
const MAX_BODY_LINES: usize = 80;
const MAX_BODY_BYTES: usize = 5000;
const MAX_LINE: usize = 240;

fn words(s: &str) -> impl DoubleEndedIterator<Item = &str> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| !w.is_empty())
}

/// How strongly `line[start..end]` looks like a definition: 0 is a use, 1 a prototype, 4 a type or function.
pub fn def_strength(line: &str, start: usize, end: usize) -> u8 {
    let (Some(pre), Some(post)) = (line.get(..start), line.get(end..)) else { return 0 };
    let trimmed = pre.trim_start();
    if let Some(d) = trimmed.strip_prefix('#') {
        return if d.trim() == "define" { 4 } else { 0 };
    }
    if ["//", "/*", "*", "--", ";;", "<!--"].iter().any(|c| trimmed.starts_with(c)) || pre.contains("//") {
        return 0;
    }
    // `use foo::{Bar}` and `import type { Bar }` bring a name in, they do not define it.
    let first = words(trimmed).next().unwrap_or("");
    if NOT_TYPES.contains(&first) {
        return 0;
    }
    let after = post.trim_start();
    let keyword = words(trimmed).find(|w| KEYWORDS.contains(w));
    if let Some(kw) = keyword
        && let Some(at) = find_word(trimmed, kw)
    {
        let gap = &trimmed[at + kw.len()..];
        let before = trimmed[..at].trim_end();
        // Text between the keyword and the name may hold generics or a receiver, nothing else.
        let receiver = match gap.trim_start().strip_prefix('(') {
            Some(r) => r.split_once(')').is_some_and(|(_, rest)| rest.trim().is_empty()),
            None => !gap.contains(['(', '{', '=', ',', ';', '"', '\'']) && !gap.trim_end().ends_with(':'),
        };
        // `.` straight after the name means the name is a receiver or package segment.
        let used = after.starts_with('.') || (after.starts_with("::") && !post.starts_with("::<"));
        let type_use = TYPE_KEYWORDS.contains(&kw) && {
            let next = after.split(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap_or("");
            let named = words(gap).any(|w| !KEYWORDS.contains(&w));
            gap.contains(['*', '&'])
                || after.starts_with(['*', '&'])
                || (named && after.starts_with('('))
                || (!next.is_empty() && !AFTER_TYPE.contains(&next))
        };
        if receiver
            && !type_use
            && gap.starts_with([' ', '\t', '!'])
            && !before.ends_with(['.', '(', '=', ',', '"'])
            && !used
        {
            return if after.starts_with(';') { 1 } else { 4 };
        }
    }
    if words(trimmed).next_back().is_some_and(|w| BINDINGS.contains(&w)) && trimmed.ends_with([' ', '\t']) {
        return if pre.len() - trimmed.len() <= 4 { 3 } else { 2 };
    }
    let binds = words(trimmed).any(|w| BINDINGS.contains(&w));
    if binds && !trimmed.contains(['=', '(', '"']) && (after.starts_with('=') || after.starts_with(':')) {
        return 3;
    }
    let tail = post.trim_end();
    if after.starts_with('(') {
        let typed = !trimmed.is_empty()
            && (trimmed.ends_with([' ', '\t', '*', '&']) || trimmed.ends_with("::"))
            && trimmed.chars().all(|c| c.is_alphanumeric() || " \t_*&:<>,[]~@?".contains(c))
            // A lone colon introduces a supertype or an annotation, not a return type.
            && !trimmed.replace("::", "").contains(':')
            && !words(trimmed).any(|w| NOT_TYPES.contains(&w));
        if typed {
            return if tail.ends_with(';') { 1 } else { 3 };
        }
        // A method in a JavaScript or TypeScript class body.
        if trimmed.is_empty() && tail.ends_with('{') && !NOT_TYPES.contains(&&line[start..end]) {
            return 2;
        }
    }
    let assigned = after.starts_with('=') && !after.starts_with("==");
    if trimmed.is_empty() && (assigned || after.starts_with(":=")) {
        return if pre.is_empty() { 2 } else { 0 };
    }
    if trimmed.is_empty() && after.starts_with(':') && (after.contains("function") || after.contains("=>")) {
        return 2;
    }
    0
}

/// The name defined on this line, if the line looks like a definition worth using as a label.
pub fn defined_name(line: &str) -> Option<(usize, usize)> {
    name_with_strength(line).map(|(s, e, _)| (s, e))
}

/// The function or type that encloses `lines[at]`, or `at` itself when it starts one.
pub fn enclosing(lines: &[&str], at: usize) -> Option<usize> {
    let depth = indent(lines[at]);
    let is_scope = |l: usize| {
        name_with_strength(lines[l]).is_some_and(|(s, _, strength)| {
            strength >= 3
                && !words(&lines[l][..s]).any(|w| BINDINGS.contains(&w) && !matches!(w, "static" | "final" | "export"))
        })
    };
    (at.saturating_sub(400)..=at).rev().find(|&l| (l == at || indent(lines[l]) < depth) && is_scope(l))
}

fn name_with_strength(line: &str) -> Option<(usize, usize, u8)> {
    if line.len() > 400 {
        return None;
    }
    let b = line.as_bytes();
    let mut i = 0;
    for _ in 0..10 {
        while i < b.len() && !is_word(b[i]) {
            i += 1;
        }
        let start = i;
        while i < b.len() && is_word(b[i]) {
            i += 1;
        }
        if start == i {
            return None;
        }
        let word = &line[start..i];
        if !KEYWORDS.contains(&word) && !NOT_TYPES.contains(&word) && !BINDINGS.contains(&word) {
            let strength = def_strength(line, start, i);
            if strength >= 3 {
                return Some((start, i, strength));
            }
        }
    }
    None
}

fn find_word(hay: &str, word: &str) -> Option<usize> {
    let b = hay.as_bytes();
    hay.match_indices(word)
        .map(|(i, _)| i)
        .find(|&i| (i == 0 || !is_word(b[i - 1])) && b.get(i + word.len()).is_none_or(|&c| !is_word(c)))
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Last line (inclusive) of the definition that starts at `start`.
pub fn body_end(lines: &[&str], start: usize) -> usize {
    let mut depth = 0i32;
    let mut parens = 0i32;
    let mut opened = false;
    let head = lines[start].trim_end();
    if head.ends_with('\\') {
        return (start..lines.len()).find(|&i| !lines[i].trim_end().ends_with('\\')).unwrap_or(lines.len() - 1);
    }
    for (n, line) in lines.iter().enumerate().skip(start).take(5000) {
        let b = line.as_bytes();
        let mut quote = 0u8;
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if quote != 0 {
                match c {
                    b'\\' => i += 1,
                    _ if c == quote => quote = 0,
                    _ => {}
                }
                i += 1;
                continue;
            }
            match c {
                b'"' | b'`' => quote = c,
                // Char literals such as '{'. A lone quote is a Rust lifetime or an apostrophe.
                b'\'' if b.get(i + 2) == Some(&b'\'') => i += 2,
                b'\'' if b.get(i + 1) == Some(&b'\\') && b.get(i + 3) == Some(&b'\'') => i += 3,
                b'/' if b.get(i + 1) == Some(&b'/') => break,
                b'(' | b'[' => parens += 1,
                b')' | b']' => parens -= 1,
                b'{' => {
                    depth += 1;
                    opened = true;
                }
                b'}' => {
                    depth -= 1;
                    if opened && depth <= 0 {
                        return n;
                    }
                }
                b';' if !opened && parens <= 0 => return n,
                _ => {}
            }
            i += 1;
        }
        if opened || parens > 0 {
            continue;
        }
        // No brace so far. The next line decides between an indented body and a one-line definition.
        let Some(next) = lines.get(n + 1) else { return n };
        let t = next.trim_start();
        let continues =
            t.starts_with(['{', '.', ':', '=', '?', ')']) || t.starts_with("where") || t.starts_with("throws");
        if !continues && !t.is_empty() && indent(next) <= indent(lines[start]) {
            return n;
        }
        if t.is_empty() || line.trim_end().ends_with(':') {
            return indented_end(lines, start);
        }
    }
    if opened { (start + MAX_BODY_LINES).min(lines.len() - 1) } else { indented_end(lines, start) }
}

fn indented_end(lines: &[&str], start: usize) -> usize {
    let base = indent(lines[start]);
    let mut end = start;
    for (i, l) in lines.iter().enumerate().skip(start + 1) {
        if l.trim().is_empty() {
            continue;
        }
        if indent(l) <= base {
            break;
        }
        end = i;
    }
    end
}

#[derive(Debug)]
struct Def {
    path: PathBuf,
    line: usize,
    score: i32,
}

fn scan(path: &Path, rel: &str, buf: &[u8], symbol: &str, owner: Option<&str>, out: &mut Vec<Def>) {
    let Ok(text) = std::str::from_utf8(buf) else { return };
    if !text.contains(symbol) {
        return;
    }
    let mut score = 0;
    if let Some(o) = owner {
        score += if find_word(text, o).is_some() { 2 } else { -4 };
    }
    if path
        .file_stem()
        .is_some_and(|s| s.to_string_lossy() == symbol || owner.is_some_and(|o| s.to_string_lossy() == o))
    {
        score += 2;
    }
    if crate::search::is_test_path(rel) {
        score -= 2;
    }
    for (n, line) in text.lines().enumerate() {
        if line.len() > 2000 || !line.contains(symbol) {
            continue;
        }
        if let Some(at) = find_word(line, symbol) {
            let s = def_strength(line, at, at + symbol.len());
            if s > 0 {
                out.push(Def { path: path.to_path_buf(), line: n, score: score + 3 * i32::from(s) });
            }
        }
    }
}

/// The source of `symbol`, plus where any other definitions of it are.
pub fn definition(root: &Path, symbol: &str, deadline: Instant) -> Result<String, String> {
    let clean = symbol.trim().trim_end_matches("()");
    let mut parts = clean.rsplit(|c: char| ".:#/$".contains(c)).filter(|p| !p.is_empty());
    let name = parts.next().unwrap_or("");
    let owner = parts.next();
    if name.is_empty() || !name.bytes().all(is_word) {
        return Err("symbol must be one identifier, such as `parse` or `Parser.parse`".into());
    }
    let mut note = String::new();
    let visit = |(buf, defs): &mut (Vec<u8>, Vec<Def>), path: &Path| {
        if read_text(path, buf) {
            let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
            scan(path, &rel, buf, name, owner, defs);
        }
    };
    let new = || (Vec::new(), Vec::new());
    let mut defs: Vec<Def> = if let Some(ix) = Index::covering(root) {
        if name.len() < 2 || name.starts_with(|c: char| c.is_ascii_digit()) || name.len() > crate::text::MAX_WORD {
            return Err("the index does not hold names this short or long. Pass a narrower root.".into());
        }
        let (paths, total) = ix.files_with_symbol(name, 4000);
        if total > paths.len() {
            let _ = writeln!(
                note,
                "note: checked {} of {total} files that use this name. Pass a narrower root.",
                paths.len()
            );
        }
        note.push_str(&ix.age_note());
        let (parts, late) = crate::search::each_path(&paths, deadline, new, visit);
        if late {
            note.push_str("note: stopped at the time limit. Pass a narrower root.\n");
        }
        parts.into_iter().flat_map(|p| p.1).collect()
    } else {
        let (parts, late) = files::walk(root, files::threads(), Some(deadline), new, visit);
        if late {
            note.push_str("note: stopped at the time limit. Pass a narrower root.\n");
        }
        parts.into_iter().flat_map(|p| p.1).collect()
    };
    defs.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)).then(a.line.cmp(&b.line)));
    let Some(best) = defs.first() else {
        return Ok(format!("{note}no definition of {name} found"));
    };
    let rel = |p: &Path| p.strip_prefix(root).unwrap_or(p).to_string_lossy().into_owned();
    let mut buf = Vec::new();
    if !read_text(&best.path, &mut buf) {
        return Err(format!("{} changed while it was being read, try again", rel(&best.path)));
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    if best.line >= lines.len() {
        return Err(format!("{} changed while it was being read, try again", rel(&best.path)));
    }
    let end = body_end(&lines, best.line);
    let mut out = format!("{note}{}:{}-{}\n", rel(&best.path), best.line + 1, end + 1);
    for (shown, line) in lines[best.line..=end].iter().enumerate() {
        if shown == MAX_BODY_LINES || out.len() > MAX_BODY_BYTES {
            let _ = writeln!(out, "[{} more lines]", end + 1 - best.line - shown);
            break;
        }
        out.push_str(clip(line, MAX_LINE));
        out.push('\n');
    }
    if defs.len() > 1 {
        out.push_str("also:");
        for d in defs.iter().skip(1).take(6) {
            let _ = write!(out, " {}:{}", rel(&d.path), d.line + 1);
        }
        if defs.len() > 7 {
            let _ = write!(out, " and {} more", defs.len() - 7);
        }
    }
    Ok(out.trim_end().to_string())
}

/// Cut `s` to at most `max` bytes without splitting a character.
pub fn clip(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strength(line: &str, name: &str) -> u8 {
        let at = find_word(line, name).unwrap();
        def_strength(line, at, at + name.len())
    }

    #[test]
    fn recognises_definitions() {
        for (line, name) in [
            ("pub(crate) async fn run<T>(x: T) {", "run"),
            ("func (s *Server) Serve(l net.Listener) error {", "Serve"),
            ("    override suspend fun <T> String.load(id: T) = 1", "load"),
            ("data class Song(val id: String)", "Song"),
            ("export default function App() {", "App"),
            ("    def parse(self, x):", "parse"),
            ("#define MAX_LEN 10", "MAX_LEN"),
            ("static int foo_bar(struct x *p)", "foo_bar"),
            ("void Foo::bar(int x) {", "bar"),
            ("    public List<String> names() {", "names"),
            ("const useThing = () => {", "useThing"),
            ("    private val cache: Map<String, Int> = mapOf()", "cache"),
            ("macro_rules! bail {", "bail"),
            ("struct foo *bar(int x)", "bar"),
            ("enum class Mode : int {", "Mode"),
            ("type Server struct {", "Server"),
        ] {
            assert!(strength(line, name) >= 3, "{line}");
        }
    }

    #[test]
    fn rejects_uses() {
        for (line, name) in [
            ("    return parse(x);", "parse"),
            ("    let y = parse(x);", "parse"),
            ("// fn parse()", "parse"),
            ("    parse(x);", "parse"),
            ("use foo::parse;", "parse"),
            ("import type { Song } from './song'", "Song"),
            ("    if (parse(x)) {", "parse"),
            ("fn other(x: Song) {", "Song"),
            ("class A : Song() {", "Song"),
            ("struct foo *bar(int x)", "foo"),
            ("    struct foo x;", "foo"),
        ] {
            assert_eq!(strength(line, name), 0, "{line}");
        }
    }

    #[test]
    fn finds_body_end() {
        let end = |s: &str| body_end(&s.lines().collect::<Vec<_>>(), 0);
        assert_eq!(end("fn a() {\n  let x = '{';\n  \"}\";\n}\nfn b() {}"), 3);
        assert_eq!(end("def a():\n    x = 1\n\n    return x\n\ndef b():"), 3);
        assert_eq!(end("int a(int x,\n      int y)\n{\n  return 1;\n}\nint b;"), 4);
        assert_eq!(end("val a = 1\nval b = 2"), 0);
        assert_eq!(end("struct A;\nstruct B {}"), 0);
        assert_eq!(end("fn f<'a>(x: &'a str) {\n  y\n}\nz"), 2);
    }
}

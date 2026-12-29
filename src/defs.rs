//! Finding where a symbol is defined, using line shape instead of a parser per language.
use crate::files::{self, read_text};
use crate::index::Index;
use crate::mask::{Family, STRING_LINE, family, mask};
use crate::text::is_word;
use memchr::memmem::Finder;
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
    "module",
    "mod",
    "macro_rules",
    "record",
    "union",
    "namespace",
    "protocol",
    "extension",
    "typealias",
    "defmodule",
    "defp",
    "sub",
    "proc",
    "message",
    "service",
    "actor",
    "concept",
    "rpc",
];
/// Keywords C also uses in front of a type name, as in `struct foo *bar(void)`.
const TYPE_KEYWORDS: &[&str] = &["struct", "enum", "union", "class"];
const AFTER_TYPE: &[&str] = &[
    "where",
    "extends",
    "final",
    "implements",
    "with",
    "derives",
    "permits",
    "sealed",
    "private",
    "constructor",
    "internal",
];
const BINDINGS: &[&str] =
    &["const", "static", "val", "var", "let", "final", "local", "constexpr", "export", "mut", "lateinit", "readonly"];
const METHOD_WORDS: &[&str] =
    &["async", "static", "public", "private", "protected", "readonly", "get", "set", "override", "abstract", "declare"];
/// Words before a parenthesis that never name a function, in any language here. `delete` and `await` can.
const CONTROL: &[&str] = &["sizeof", "typeof", "if", "for", "while", "switch", "catch", "return", "else", "new"];
const CONSTRUCTOR_WORDS: &[&str] =
    &["public", "private", "protected", "internal", "explicit", "inline", "constexpr", "static", "virtual"];
/// Script keywords that a parenthesis and a block can follow.
const SCRIPT_CONTROL: &[&str] =
    &["if", "for", "while", "switch", "catch", "with", "function", "super", "return", "await"];
const C_TYPE_WORDS: &[&str] = &[
    "static",
    "inline",
    "const",
    "struct",
    "enum",
    "union",
    "void",
    "char",
    "int",
    "unsigned",
    "signed",
    "long",
    "short",
    "extern",
    "virtual",
    "constexpr",
    "bool",
    "float",
    "double",
];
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
    "package",
    "extends",
    "implements",
];
/// A line that starts like this carries on the definition above it.
const CONTINUES: &[&str] =
    &["where", "throws", "extends", "implements", "else", "catch", "finally", "noexcept", "const", "override", "with"];
const MAX_BODY_LINES: usize = 80;
/// Limits for generated files that repeat one name without end.
const MAX_USES_PER_LINE: usize = 20;
const MAX_DEFS_PER_FILE: usize = 1000;
const MAX_BODY_BYTES: usize = 5000;
const MAX_LINE: usize = 240;
/// Equally good definitions to print in full, and to list when there are more.
const MAX_SHOWN: usize = 3;
const MAX_LISTED: usize = 12;

/// `definition` prefers the strongest line. These also mark what can label a search result.
const PROTOTYPE: u8 = 1;
const LOCAL: u8 = 2;
const VALUE: u8 = 3;
const SCOPE: u8 = 4;

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn words(s: &str) -> impl DoubleEndedIterator<Item = &str> {
    s.split(|c| !is_ident(c)).filter(|w| !w.is_empty())
}

/// `s` without one leading `<...>` group.
fn skip_generics(s: &str) -> &str {
    let t = s.trim_start();
    if !t.starts_with('<') {
        return t;
    }
    let mut depth = 0;
    // Real parameter lists are short. The limit keeps a file full of `<` from being scanned once per occurrence.
    for (i, c) in t.char_indices().take(1000) {
        match c {
            '<' => depth += 1,
            '>' if !t[..i].ends_with(['-', '=']) => {
                depth -= 1;
                if depth == 0 {
                    return t[i + 1..].trim_start();
                }
            }
            _ => {}
        }
    }
    t
}

/// The last word of `s` that satisfies `f`, with its offset.
fn last_word(s: &str, f: impl Fn(&str) -> bool) -> Option<(usize, &str)> {
    let w = words(s).rev().find(|w| f(w))?;
    Some((w.as_ptr() as usize - s.as_ptr() as usize, w))
}

/// True when nothing but generics, a receiver or a macro name stands between a keyword and the name it defines.
fn introduces(keyword: &str, gap: &str, fam: Family) -> bool {
    if !gap.starts_with([' ', '\t', '!', '*', '<', '(']) {
        return false;
    }
    let mut rest = skip_generics(gap.trim_start_matches(['!', '*']));
    if fam == Family::Go && keyword == "func" && rest.starts_with('(') {
        return rest.split_once(')').is_some_and(|(_, r)| r.trim().is_empty());
    }
    rest = rest.trim_end();
    if matches!(keyword, "fun" | "func" | "function" | "def") && rest.ends_with('.') {
        // `fun List<T>.name`, `def self.name`
        return !rest.contains(['(', '=', '{', ';']);
    }
    if TYPE_KEYWORDS.contains(&keyword) {
        // `class EXPORT Name`
        return rest.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    }
    rest.is_empty()
}

/// How strongly `line[start..end]` looks like a definition, where `line` has its strings and comments blanked.
/// 0 is a use and `SCOPE` is a type or function.
pub fn def_strength(line: &str, start: usize, end: usize, fam: Family) -> u8 {
    let (Some(pre), Some(post)) = (line.get(..start), line.get(end..)) else { return 0 };
    let trimmed = pre.trim_start();
    if let Some(d) = trimmed.strip_prefix('#')
        && !d.starts_with('[')
    {
        return if d.trim() == "define" { VALUE } else { 0 };
    }
    // `use foo::{Bar}` and `return bar(x)` start with a word that rules a definition out.
    if words(trimmed).next().is_some_and(|w| NOT_TYPES.contains(&w)) {
        return 0;
    }
    // PowerShell names such as `Get-Item` are one word.
    if fam == Family::Other && post.starts_with('-') && post[1..].starts_with(is_ident) {
        return 0;
    }
    let after = post.trim_start();
    let after_ident = after.split(|c| !is_ident(c)).next().unwrap_or("");
    let past = skip_generics(post);
    // The name is a receiver or a path segment, not what the line defines.
    if past.starts_with(['.', '?']) && !past.starts_with("...") || after.starts_with("::") && !after.starts_with("::<")
    {
        return 0;
    }

    if let Some((at, kw)) = last_word(trimmed, |w| KEYWORDS.contains(&w))
        && introduces(kw, &trimmed[at + kw.len()..], fam)
        && !trimmed[..at].trim_end().ends_with(['.', '(', '=', ',', '?', '&', '|'])
    {
        // `import { type Foo, type Bar as Baz }`
        let listed = kw == "type" && (after.is_empty() || after.starts_with([',', '}']) || after_ident == "as");
        let used_as_type = TYPE_KEYWORDS.contains(&kw)
            && (after.starts_with(['*', '&', ')', ',', '>'])
                || !after_ident.is_empty()
                    && !AFTER_TYPE.contains(&after_ident)
                    && !(fam == Family::Kotlin && after_ident == "actual"));
        // `for record in log` in Python.
        if !used_as_type && !listed && &line[start..end] != "in" {
            return if after.starts_with(';') && !matches!(kw, "class" | "struct" | "mod" | "record" | "object")
                || after.starts_with(';') && fam == Family::TypeFirst
            {
                PROTOTYPE
            } else {
                SCOPE
            };
        }
    }
    if trimmed.starts_with("typedef ") && (after.starts_with(';') || trimmed.ends_with("(*") && after.starts_with(')'))
    {
        return SCOPE;
    }

    let width = pre[..pre.len() - trimmed.len()].bytes().map(|b| if b == b'\t' { 4 } else { 1 }).sum::<usize>();
    let shallow = |s: u8| if width <= 4 { s } else { LOCAL.min(s) };
    let bound = last_word(trimmed, |w| {
        BINDINGS.contains(&w) || fam == Family::TypeFirst && matches!(w, "public" | "private" | "protected")
    });
    // `&mut T` and `x: mut T` pass something mutable, and only `let mut x` binds it.
    let binds = |&(at, w): &(usize, &str)| {
        let before = trimmed[..at].trim_end();
        let in_params = before.matches('(').count() > before.matches(')').count() && fam != Family::Kotlin;
        !in_params
            // `return@let` names a lambda.
            && !before.ends_with('@')
            && (w != "mut"
                || words(before).next_back().is_some_and(|b| BINDINGS.contains(&b))
                    && !before.ends_with([':', '&', '*', ',']))
    };
    if let Some((at, w)) = bound.filter(binds) {
        let gap = &trimmed[at + w.len()..];
        // `val Context.store` binds an extension property.
        let direct = gap.trim().is_empty()
            || fam == Family::Kotlin
                && gap.trim_end().ends_with('.')
                && !gap.contains(['=', '(', ':'])
                && !words(gap).any(|w| w == "by");
        let typed = fam == Family::Go
            || after_ident.is_empty()
            || after_ident == "by"
            || fam == Family::Kotlin && after.starts_with("get(");
        if direct
            && BINDINGS.contains(&w)
            && gap.starts_with([' ', '\t'])
            && typed
            && (!after.is_empty() || fam == Family::Kotlin)
            && !after.starts_with(['(', ')', '*', '&', '<', '>', '{', '['])
        {
            return shallow(VALUE);
        }
        // `public static final String NAME = ...`
        let plain =
            gap.chars().all(|c| is_ident(c) || " \t*&<>,[]?.@".contains(c)) && gap.ends_with([' ', '\t', '*', '&']);
        if fam == Family::TypeFirst
            && plain
            && !gap.trim().is_empty()
            && (after.starts_with(['=', ';'])
                || after.starts_with('[') && BINDINGS.contains(&w) && !gap.contains(['?', '.', '@']))
            && !after.starts_with("==")
        {
            return shallow(VALUE);
        }
    }

    if past.starts_with('(') {
        match fam {
            Family::TypeFirst => {
                // `ready && check(x)` is an expression, and `void * alloc(x)` is not.
                let argument = after.trim_end().ends_with("),")
                    && !after.contains(':')
                    && after.matches('(').count() == after.matches(')').count();
                // Indented, `a * check(b)` is usually the rest of an expression, unless it opens a body or names a C type.
                let indented = pre.len() > trimmed.len();
                let product = [" * ", " & ", " && "].iter().any(|op| trimmed.contains(op))
                    && !after.trim_end().ends_with('{')
                    && !words(trimmed).next().is_some_and(|w| C_TYPE_WORDS.contains(&w));
                let generic = trimmed.contains('<') && trimmed.contains('>');
                let expression = argument
                    || indented && product
                    || CONTROL.contains(&&line[start..end])
                    || trimmed.starts_with(|c: char| c.is_ascii_digit())
                    || trimmed.starts_with("&&")
                    || trimmed.contains(" ? ") && !trimmed.contains(" ? extends ");
                let named = trimmed.trim_end().ends_with('~') || words(trimmed).next().is_some();
                let typed = named
                    && !expression
                    && (trimmed.ends_with([' ', '\t', '*', '&', '~']) || trimmed.ends_with("::"))
                    && trimmed.chars().all(|c| is_ident(c) || " \t_*&:<>,[]~@?.".contains(c))
                    // A lone colon introduces a supertype or an annotation, not a return type.
                    && !trimmed.replace("::", "").contains(':')
                    // A Java type parameter or wildcard can have an upper bound.
                    && !words(trimmed).any(|w| NOT_TYPES.contains(&w) && !(w == "extends" && generic));
                // The return type of a C function may stand alone on the line above.
                let alone = pre.is_empty() && !after.trim_end().ends_with([';', ',']);
                if typed || alone {
                    // A constructor repeats the name of its type, and the type is the better answer.
                    let modifiers = trimmed
                        .find('<')
                        .filter(|&i| skip_generics(&trimmed[i..]).is_empty())
                        .map_or(trimmed, |i| &trimmed[..i]);
                    let constructor = trimmed.trim_end().ends_with('~')
                        || words(modifiers).all(|w| CONSTRUCTOR_WORDS.contains(&w))
                        || trimmed.ends_with("::") && words(trimmed).next_back() == line.get(start..end);
                    return if after.trim_end().ends_with(';') {
                        PROTOTYPE
                    } else if constructor && !alone {
                        VALUE
                    } else {
                        SCOPE
                    };
                }
            }
            Family::Script => {
                let modifiers = words(trimmed).all(|w| METHOD_WORDS.contains(&w))
                    && trimmed.chars().all(|c| is_ident(c) || " \t*#".contains(c));
                let call = trimmed.is_empty() && SCRIPT_CONTROL.contains(&&line[start..end]);
                // Without a modifier, only the block after the parameters tells a method from a call.
                let method =
                    if trimmed.is_empty() { opens_block(past) } else { !after.trim_end().ends_with([';', ',', ')']) };
                if modifiers && !call && !pre.is_empty() && method {
                    return SCOPE;
                }
            }
            Family::Shell if trimmed.is_empty() && after.starts_with("()") => return SCOPE,
            _ => {}
        }
    }
    if pre.is_empty() && (after.starts_with('=') && !after.starts_with("==") || after.starts_with(":=")) {
        return LOCAL;
    }
    if fam == Family::Script && trimmed.is_empty() {
        let value = after.trim_start_matches([':', '=']).trim_start();
        if after.starts_with([':', '='])
            && (value.starts_with("function") || value.starts_with("async") || after.contains("=>"))
        {
            return LOCAL;
        }
    }
    0
}

/// The first name `line` defines, its end and its strength, if it is worth using as a label.
fn first_defined(line: &str, fam: Family) -> Option<(usize, usize, u8)> {
    if line.len() > 400 {
        return None;
    }
    let b = line.as_bytes();
    let mut i = 0;
    for _ in 0..12 {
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
        if !KEYWORDS.contains(&word) && !CONTROL.contains(&word) && !BINDINGS.contains(&word) {
            let strength = def_strength(line, start, i, fam);
            if strength >= VALUE {
                return Some((start, i, strength));
            }
        }
    }
    None
}

/// Call `f` with each name that `buf` seems to define. Comments and strings are not blanked here, which is faster and
/// only costs an index a few extra words.
pub fn each_defined_name(buf: &[u8], path: &str, mut f: impl FnMut(&[u8])) {
    let fam = family(path);
    if fam == Family::Text {
        return;
    }
    let has = |line: &[u8], words: &[&[u8]]| words.iter().any(|w| line.windows(w.len()).any(|x| x == *w));
    for line in buf.split(|&b| b == b'\n') {
        if !(4..=400).contains(&line.len()) {
            continue;
        }
        // Checking a line in full is slow, and most lines are ruled out by their first and last bytes.
        let start = line.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(line.len());
        let deep = start > 8 || line[..start].iter().filter(|&&b| b == b'\t').count() > 2;
        let code = &line[start..];
        let starts =
            code.first().is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'@' | b'#' | b'~' | b'<'));
        if deep || !starts || code.starts_with(b"import ") || code.starts_with(b"return ") {
            continue;
        }
        // In these languages a line that ends a statement is a call, a field or a prototype, except for constants.
        let statement = fam == Family::TypeFirst && code.trim_ascii_end().ends_with(b";");
        if statement && !has(code, &[b"static", b"const", b"typedef"]) {
            continue;
        }
        if let Ok(line) = std::str::from_utf8(line)
            && let Some((s, e, _)) = first_defined(line, fam)
        {
            f(&line.as_bytes()[s..e]);
        }
    }
}

pub fn defined_name(line: &str, fam: Family) -> Option<(usize, usize)> {
    first_defined(line, fam).map(|(s, e, _)| (s, e))
}

/// True for a line that ends a signature or starts its block, such as `) {`, `}) {` or `{`.
fn is_tail(code: &str) -> bool {
    code.starts_with([')', '{', ']']) || code.starts_with("})") || code.starts_with("}:")
        // A constructor argument can end with a chained call, as in `}.array()) {`.
        || code.starts_with("}.") && code.matches(')').count() > code.matches('(').count()
}

/// Lines whose blocks contain `at`, from the inside out. `lines` must be masked.
fn ancestors<'a>(lines: &'a [&str], at: usize) -> impl Iterator<Item = usize> + 'a {
    // A closing brace sits level with the line that opens its block.
    let mut min = indent(lines[at]) + usize::from(lines[at].trim_start().starts_with(['}', ')', ']']));
    (at.saturating_sub(5000)..at).rev().filter(move |&l| {
        let t = lines[l].trim_start();
        if t.is_empty() || t.starts_with('#') || indent(lines[l]) >= min {
            return false;
        }
        // `) {` closes a signature whose first line has the same indent, so that line must still count.
        let tail = is_tail(t);
        min = indent(lines[l]) + usize::from(tail);
        !tail
    })
}

/// The function or type that encloses `lines[at]`, or `at` itself when it starts one.
pub fn enclosing(lines: &[&str], at: usize, fam: Family) -> Option<usize> {
    let is_scope = |l: usize| {
        first_defined(lines[l], fam).is_some_and(|(s, e, strength)| {
            let after = skip_generics(&lines[l][e..]);
            // `static int f(` is a function and `static int x =` is not.
            let value = !after.starts_with('(')
                && (after.starts_with(['=', ';', ':'])
                    || last_word(&lines[l][..s], |w| BINDINGS.contains(&w)).is_some());
            strength == SCOPE || strength == VALUE && !value
        })
    };
    // A comment is blank here and belongs to the code below it.
    let at = (at..lines.len()).find(|&l| !lines[l].trim().is_empty())?;
    if is_scope(at) { Some(at) } else { ancestors(lines, at).find(|&l| is_scope(l)) }
}

fn find_words<'a>(hay: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    hay.match_indices(word).map(|(i, _)| i).filter(move |&i| whole_word(hay.as_bytes(), i, word.len()))
}

fn whole_word(b: &[u8], i: usize, len: usize) -> bool {
    (i == 0 || !is_word(b[i - 1])) && b.get(i + len).is_none_or(|&c| !is_word(c))
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Last line (inclusive) of the definition that starts at `start`. `lines` must be masked.
pub fn body_end(lines: &[&str], start: usize, fam: Family) -> usize {
    // Brackets that never balance, as after an odd `#ifdef`, leave only the indentation to go by.
    body_within(lines, start, fam, 5000).unwrap_or_else(|| indented_end(lines, start))
}

/// Like `body_end`, but `None` when the end is more than `limit` lines away.
pub fn body_within(lines: &[&str], start: usize, fam: Family, limit: usize) -> Option<usize> {
    let last = lines.len() - 1;
    if lines[start].trim_start().starts_with("#define") {
        return Some((start..lines.len()).find(|&i| !lines[i].trim_end().ends_with('\\')).unwrap_or(last));
    }
    if fam == Family::Shell && lines[start].trim_end().ends_with('{') {
        // Quotes nest in `"$(...)"`, so the brace level with the first line is the safer guide.
        let at = indent(lines[start]);
        return (start + 1..lines.len().min(start + limit))
            .find(|&i| indent(lines[i]) == at && lines[i].trim_start().starts_with('}'));
    }
    // Only a type can list more supertypes after a comma. Elsewhere it separates sibling items.
    let is_type = words(lines[start]).any(|w| TYPE_KEYWORDS.contains(&w) || matches!(w, "interface" | "object"));
    let mut open: Vec<u8> = Vec::new();
    // Inside a `throws` or `where` list that goes on after a comma.
    let mut lists = false;
    let mut resume = start;
    for n in start..lines.len().min(start + limit) {
        if n < resume {
            continue;
        }
        let line = lines[n];
        // A comment between two parts of a definition is blank here. The limit keeps long blank runs cheap.
        let next = lines[n + 1..].iter().take(32).map(|l| l.trim_start()).find(|l| !l.is_empty()).unwrap_or("");
        let carries_on = |rest: &str| {
            rest.starts_with(['{', '.', '=', '?', ',', '|', '&', '[', '>', ':'])
                || is_type && rest.starts_with("permits ")
                || words(rest).next().is_some_and(|w| {
                    // After a C++ signature these qualify it. Elsewhere they start the next declaration.
                    let qualifier = !matches!(w, "const" | "override" | "noexcept")
                        || fam == Family::TypeFirst && line.trim_end().ends_with(')');
                    // Mixins follow a type. Elsewhere `with` is a name or a call.
                    CONTINUES.contains(&w) && rest.starts_with(w) && qualifier && (w != "with" || is_type)
                })
        };
        for (i, &c) in line.as_bytes().iter().enumerate() {
            match c {
                b'(' | b'[' | b'{' => open.push(c),
                b')' | b']' => {
                    open.pop();
                }
                b'}' if open.pop() == Some(b'{') && open.is_empty() => {
                    // `}` can also end an inline type, or a lambda in the middle of an expression.
                    let rest = line[i + 1..].trim_start();
                    let next_chains = next.starts_with(['.', '?', '|', '&', '>'])
                        || words(next)
                            .next()
                            .is_some_and(|w| matches!(w, "else" | "catch" | "finally") && next.starts_with(w));
                    if !(carries_on(rest) || rest.is_empty() && next_chains) {
                        return Some(n);
                    }
                }
                b';' if open.is_empty() => return Some(n),
                _ => {}
            }
        }
        if !open.is_empty() {
            continue;
        }
        if fam == Family::Indented {
            let end = indented_end(lines, start);
            return Some(if lines.get(end + 1).is_some_and(|l| l.trim() == "end") { end + 1 } else { end });
        }
        // A string that goes on below: continue after its last line, which may also hold code.
        let mut string_end = n;
        for (i, l) in lines.iter().enumerate().skip(n + 1) {
            if l.as_bytes().first() == Some(&STRING_LINE) {
                string_end = i;
                // Code after the closing mark: the string is over, and the next one is not part of it.
                if l.as_bytes().last() != Some(&STRING_LINE) {
                    break;
                }
            } else if !l.is_empty() {
                break;
            }
        }
        if string_end > n {
            resume = string_end;
            continue;
        }
        let starts_list = |w: &str| matches!(w, "extends" | "implements" | "throws" | "where" | "permits" | "with");
        let (code, last) = (line.trim_end(), words(line).next_back().unwrap_or(""));
        let opens_list = starts_list(last) && code.ends_with(last)
            || fam == Family::TypeFirst && (code.ends_with(") :") || code.ends_with("):"));
        let initialiser = fam == Family::TypeFirst
            && (line.contains(") :") || line.contains("):") || line.trim_start().starts_with(':'));
        lists = opens_list
            || code.ends_with(',') && (lists || initialiser || words(line).any(|w| matches!(w, "throws" | "where")));
        // `cond ?` hangs, and `Int?` is a finished type.
        let hangs = line.trim_end().ends_with(['=', '&', '|', '+', ':'])
            || line.trim_end().ends_with(" ?")
            || is_type && line.trim_end().ends_with(',')
            || lists
            || line.trim_end().ends_with("->")
            || line.trim_end().ends_with("=>");
        // A finished value is not followed by its own block, and `with(x) {` in Kotlin is a call.
        let bound = line.contains('=') && words(line).any(|w| matches!(w, "let" | "var" | "val" | "const" | "local"));
        let separate = bound && next.starts_with('{') && !line.contains("function")
            || next.starts_with("with") && !next.starts_with("with ");
        if hangs || !separate && carries_on(next) || next.starts_with("->") || next.starts_with("&&") {
            continue;
        }
        // A blanked comment is a line of spaces, and it may stand between a property and its getter.
        let below = lines[n + 1..].iter().take(32).find(|l| l.is_empty() || !l.trim().is_empty());
        let deeper = below.is_some_and(|l| indent(l) > indent(lines[start]));
        return Some(if deeper { indented_end(lines, start) } else { n });
    }
    None
}

fn indented_end(lines: &[&str], start: usize) -> usize {
    let base = indent(lines[start]);
    let mut end = start;
    for (i, l) in lines.iter().enumerate().skip(start + 1) {
        if l.trim().is_empty() {
            continue;
        }
        // A multiline string can close at column zero with a comma or parenthesis after it.
        if l.as_bytes().first() == Some(&STRING_LINE) {
            end = i;
            continue;
        }
        // A closing bracket at the starting indent ends the signature, not the body.
        if indent(l) < base || indent(l) == base && !l.trim_start().starts_with([')', ']']) {
            break;
        }
        end = i;
    }
    end
}

/// True when a parameter list and an optional return type are followed by a block, as in a script method.
fn opens_block(rest: &str) -> bool {
    let mut depth = 0;
    for (i, c) in rest.char_indices().take(4000) {
        match c {
            '(' => depth += 1,
            ')' if depth == 1 => return rest[i + 1..].trim_start().starts_with(['{', ':']),
            ')' => depth -= 1,
            _ => {}
        }
    }
    false
}

/// True when the parameter list that follows is closed by `;`, as in a header or a `native` method.
fn is_prototype(rest: &str) -> bool {
    let rest = skip_generics(clip(rest, 4000));
    if !rest.starts_with('(') {
        return false;
    }
    let mut depth = 0;
    for (i, c) in rest.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            '{' | '=' if depth == 0 => return false,
            ';' if depth == 0 => return true,
            '\n' if depth == 0 => {
                let next = rest[i..].trim_start();
                if !(next.starts_with([';', '{', '-', ':'])
                    || words(next).next().is_some_and(|w| CONTINUES.contains(&w)))
                {
                    return false;
                }
            }
            _ => {}
        }
    }
    false
}

/// Only direct entries of an enum count, never names in their constructor arguments.
fn enum_entry(lines: &[&str], n: usize, at: usize, end: usize) -> bool {
    let line = lines[n];
    let after = line[end..].trim_start();
    if !after.is_empty() && !after.starts_with([',', ';', '(', '{', '}']) {
        return false;
    }
    let before = &line[..at];
    let (header, entries) = if let Some((head, entries)) = before.split_once('{') {
        (head, entries)
    } else {
        if !before.trim().is_empty() && !before.trim_end().ends_with(',') {
            return false;
        }
        let Some(parent) = ancestors(lines, n).next() else { return false };
        let head = lines[parent].trim_end();
        if head.contains('{') && !head.ends_with('{') {
            return false;
        }
        (head, before)
    };
    header.contains("enum class ")
        && entries.split(',').all(|e| e.trim().chars().all(is_ident))
        && (entries.trim().is_empty() || entries.trim_end().ends_with(','))
}

#[derive(Debug)]
struct Def {
    path: PathBuf,
    line: usize,
    score: i32,
    /// The definition sits in the owner that was asked for, or none was.
    owned: bool,
}

fn scan(
    path: &Path,
    rel: &str,
    buf: &[u8],
    symbol: &str,
    finder: &Finder<'_>,
    owner: Option<&str>,
    out: &mut Vec<Def>,
) {
    // Masking leaves words intact or hides them entirely. Only lossy UTF-8 can introduce a new word.
    if !symbol.contains('\u{fffd}') && !finder.find_iter(buf).any(|i| whole_word(buf, i, symbol.len())) {
        return;
    }
    let text = crate::text::source(buf);
    let fam = family(rel);
    let masked = mask(&text, rel);
    let mut hits =
        finder.find_iter(masked.as_bytes()).filter(|&i| whole_word(masked.as_bytes(), i, symbol.len())).peekable();
    if hits.peek().is_none() {
        return;
    }
    let lines: Vec<&str> = masked.lines().collect();
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut base = 0;
    if stem == symbol {
        base += 2;
    }
    if crate::search::is_test_path(rel) {
        base -= 2;
    }
    // Samples and benchmarks copy the names of the code they show.
    if rel.split('/').any(|p| {
        matches!(
            p,
            "sample" | "samples" | "example" | "examples" | "demo" | "demos" | "bench" | "benches" | "benchmarks"
        )
    }) {
        base -= 1;
    }
    if fam == Family::Text {
        base -= 10;
    }
    let imports = crate::search::import_lines(&lines);
    let mut found = 0;
    let mut go_block = false;
    // Files that never mention the owner need no tracking.
    let tracked = owner.filter(|o| text.contains(o));
    // The blocks open around the current line, as indent and whether the line that opens them names the owner.
    // This is `ancestors` in one forward pass.
    let mut blocks: Vec<(usize, bool)> = Vec::new();
    let mut owners = 0;
    let mut opener = None;
    for (n, line) in lines.iter().enumerate() {
        if let Some(o) = tracked {
            if let Some(block) = opener.take() {
                blocks.push(block);
                owners += usize::from(block.1);
            }
            let code = line.trim_start();
            if !code.is_empty() && !code.starts_with('#') && !is_tail(code) {
                while blocks.last().is_some_and(|b| b.0 >= indent(line)) {
                    owners -= usize::from(blocks.pop().is_some_and(|b| b.1));
                }
                opener = Some((indent(line), find_words(line, o).next().is_some()));
            }
        }
        // Go lists constants, variables and types without repeating the keyword.
        let indented = line.starts_with(['\t', ' ']);
        if fam == Family::Go && !line.is_empty() && !indented {
            go_block = ["const (", "var (", "type ("].iter().any(|k| line.starts_with(k));
        }
        let offset = line.as_ptr() as usize - masked.as_ptr() as usize;
        let mut best = None;
        let mut used = 0;
        // Drain even skipped lines so the next hit always belongs to this line or a later one.
        while let Some(hit) = hits.next_if(|&i| i < offset + line.len()) {
            if line.len() > 2000 || imports[n] || used == MAX_USES_PER_LINE {
                continue;
            }
            used += 1;
            let at = hit - offset;
            let end = at + symbol.len();
            let mut s = def_strength(line, at, end, fam);
            if s >= VALUE && is_prototype(&masked[offset + end..]) {
                s = PROTOTYPE;
            }
            if s == 0 && fam == Family::Script && at > 0 && line[..at].trim().is_empty() && line[end..].trim() == "(" {
                let from = offset + end;
                s = if opens_block(&masked[from..]) && !SCRIPT_CONTROL.contains(&symbol) { SCOPE } else { 0 };
            }
            if s == 0 && fam == Family::Kotlin && enum_entry(&lines, n, at, end) {
                s = VALUE;
            }
            if s == 0
                && go_block
                && indented
                && line[..at].trim().is_empty()
                && !line[end..].starts_with(['.', '(', ':'])
            {
                s = VALUE;
            }
            if best.is_none_or(|(strength, _)| s >= strength) {
                best = Some((s, at));
            }
        }

        let Some((strength @ 1.., at)) = best else { continue };
        let owned = owner.is_none_or(|o| owners > 0 || find_words(&line[..at], o).next().is_some());
        // A module or file can be the owner too, as in `config.load`.
        let by_file = owner.is_some_and(|o| o == stem);
        let score = base + 3 * i32::from(strength) + if owned { 20 } else { 0 } + if by_file { 10 } else { 0 };
        let owned = owned || by_file;
        found += 1;
        // Past the limit, only the owner that was asked for is worth keeping.
        if found <= MAX_DEFS_PER_FILE || owner.is_some() && owned {
            out.push(Def { path: path.to_path_buf(), line: n, score, owned });
        }
    }
}

fn type_header(line: &str, name: &str, fam: Family) -> bool {
    const TYPES: &[&str] = &[
        "class",
        "struct",
        "enum",
        "trait",
        "interface",
        "object",
        "type",
        "record",
        "union",
        "protocol",
        "extension",
        "message",
        "service",
        "actor",
    ];
    let Some((s, e, SCOPE)) = first_defined(line, fam) else { return false };
    let keyword = last_word(&line[..s], |w| KEYWORDS.contains(&w));
    &line[s..e] == name
        && keyword.is_some_and(|(at, w)| TYPES.contains(&w) && introduces(w, &line[at + w.len()..s], fam))
}

/// Keep multiline parameters, but stop before a body or initializer.
fn signature(lines: &[&str], code: &[&str]) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for (&line, &masked) in lines.iter().zip(code) {
        let mut end = masked.trim_end().len();
        for (i, c) in masked.bytes().enumerate() {
            match c {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth = depth.saturating_sub(1),
                b'{' | b'=' | b';' if depth == 0 => {
                    end = i;
                    break;
                }
                _ => {}
            }
        }
        let part = line[..end].trim();
        if !part.is_empty() {
            if !out.is_empty() && !out.ends_with('(') && !part.starts_with(')') {
                out.push(' ');
            }
            let clipped = clip(part, MAX_LINE.saturating_sub(out.len()));
            out.push_str(clipped);
            if clipped.len() < part.len() {
                out.push_str("...");
                break;
            }
        }
        if depth == 0 || out.len() >= MAX_LINE {
            break;
        }
    }
    out
}

fn outline(out: &mut String, lines: &[&str], code: &[&str], start: usize, fam: Family, shown: usize) {
    let from = out.len();
    let (max_lines, max_bytes) = (MAX_BODY_LINES / shown, MAX_BODY_BYTES / shown);
    let _ = writeln!(out, "{}", clip(lines[0].trim(), MAX_LINE));
    let base = indent(code[0]);
    let member = code.iter().skip(1).filter(|l| !l.trim().is_empty()).map(|l| indent(l)).filter(|&n| n > base).min();
    let mut depth = 0usize;
    let mut entries = Vec::new();
    for (i, line) in code.iter().enumerate() {
        let direct = if fam == Family::Indented {
            depth == 0 && Some(indent(line)) == member
        } else {
            depth == 1 && (indent(line) <= base || Some(indent(line)) == member)
        };
        for c in line.bytes() {
            match c {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        let t = line.trim();
        let annotated = t.starts_with(['@', '#']) && first_defined(line, fam).is_some();
        if !direct
            || !(t.starts_with(is_ident) || annotated)
            || matches!(t, "public:" | "private:" | "protected:" | "end")
        {
            continue;
        }
        let sig = signature(&lines[i..], &code[i..]);
        entries.push((i, sig));
    }
    // A long list of fields can otherwise hide every method.
    if entries.len() > max_lines || entries.iter().map(|(_, s)| s.len() + 8).sum::<usize>() > max_bytes {
        // The parenthesis of a method comes before any type or value.
        let is_method =
            |s: &str| s.split([':', '=']).next().is_some_and(|head| head.contains('(') && !head.contains(" by "));
        entries.sort_by_key(|(_, s)| (!is_method(s), s.starts_with("private ")));
    }
    for (n, (i, sig)) in entries.iter().enumerate() {
        if n == max_lines || out.len() - from + sig.len() + 10 > max_bytes {
            let _ = writeln!(out, "[{} more members]", entries.len() - n);
            break;
        }
        let _ = writeln!(out, "{}: {sig}", start + i + 1);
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
    let finder = Finder::new(name);
    let visit = |(buf, defs): &mut (Vec<u8>, Vec<Def>), path: &Path| {
        if read_text(path, buf) {
            let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
            scan(path, &rel, buf, name, &finder, owner, defs);
        }
    };
    let new = || (Vec::new(), Vec::new());
    let (parts, late) = if let Some(ix) = Index::covering(root) {
        let Some((paths, total)) = ix.files_with_symbol(name, owner, 4000) else {
            return Err("the index does not hold names this short or long. Pass a narrower root.".into());
        };
        if total > paths.len() {
            let _ = writeln!(
                note,
                "note: checked {} of {total} files that use this name. Pass a narrower root.",
                paths.len()
            );
        }
        note.push_str(&ix.age_note());
        crate::search::each_path(&paths, deadline, new, visit)
    } else {
        files::walk(root, files::threads(), Some(deadline), new, visit)
    };
    if late {
        note.push_str("note: stopped at the time limit. Pass a narrower root.\n");
    }
    let mut defs: Vec<Def> = parts.into_iter().flat_map(|p| p.1).collect();
    defs.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)).then(a.line.cmp(&b.line)));
    let Some(best) = defs.first() else {
        return Ok(format!("{note}no definition of {name} found"));
    };
    let rel = |p: &Path| p.strip_prefix(root).unwrap_or(p).to_string_lossy().into_owned();
    if let Some(o) = owner
        && !best.owned
    {
        // The code of an unrelated type would only mislead, so just say where the name exists.
        let _ = write!(note, "no {name} inside {o}. Elsewhere:");
        for d in defs.iter().take(6) {
            let _ = write!(note, " {}:{}", rel(&d.path), d.line + 1);
        }
        if defs.len() > 6 {
            let _ = write!(note, " and {} more", defs.len() - 6);
        }
        return Ok(note);
    }
    // Several equally good definitions: guessing one would look like an answer, so show them all or list them.
    let ties = defs.iter().take_while(|d| d.score == best.score).count();
    let mut out = note;
    if ties > MAX_SHOWN {
        let _ = writeln!(out, "{ties} definitions of {name}. Ask for `Owner.{name}` or pass a narrower root:");
        // Ties are sorted by path, so one file at a time is enough, however large the files are.
        let mut current: Option<(&Path, Source)> = None;
        for d in &defs[..ties.min(MAX_LISTED)] {
            if current.as_ref().is_none_or(|(p, _)| *p != d.path) {
                drop(current.take());
                current = Source::read(&d.path, rel(&d.path)).map(|s| (d.path.as_path(), s));
            }
            let Some((_, s)) = &current else { continue };
            s.list(&mut out, d.line);
        }
        if ties > MAX_LISTED {
            let _ = writeln!(out, "and {} more", ties - MAX_LISTED);
        }
        return Ok(out.trim_end().to_string());
    }
    if ties > 1 {
        let _ = writeln!(out, "{ties} equally good matches, in no order. `Owner.{name}` or a narrower root picks one:");
    }
    for d in &defs[..ties] {
        let path = rel(&d.path);
        let Some(s) = Source::read(&d.path, path.clone()) else {
            return Err(format!("{path} changed while it was being read, try again"));
        };
        s.print(&mut out, d.line, name, ties);
    }
    // Prototypes and mentions in documents are noise once the real definition is shown.
    let others: Vec<&Def> = defs.iter().skip(ties).filter(|d| d.score >= best.score - 9).collect();
    if !others.is_empty() {
        out.push_str("also:");
        for d in others.iter().take(6) {
            let _ = write!(out, " {}:{}", rel(&d.path), d.line + 1);
        }
        if others.len() > 6 {
            let _ = write!(out, " and {} more", others.len() - 6);
        }
    }
    Ok(out.trim_end().to_string())
}

/// A file that holds a definition, with its masked copy.
struct Source {
    path: String,
    text: String,
    masked: String,
    fam: Family,
}

impl Source {
    fn read(file: &Path, path: String) -> Option<Self> {
        let mut buf = Vec::new();
        if !read_text(file, &mut buf) {
            return None;
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        let masked = mask(&text, &path);
        let fam = family(&path);
        Some(Self { path, text, masked, fam })
    }

    /// One line that tells this definition from others with the same name.
    fn list(&self, out: &mut String, line: usize) {
        let code: Vec<&str> = self.masked.lines().collect();
        let Some(signature) = self.text.lines().nth(line).filter(|_| line < code.len()) else { return };
        let owner = ancestors(&code, line).find_map(|l| {
            if ["impl ", "impl<"].iter().any(|k| code[l].trim_start().starts_with(k)) {
                return Some(code[l].trim().trim_end_matches('{').trim_end());
            }
            first_defined(code[l], self.fam).filter(|d| d.2 == SCOPE).map(|(s, e, _)| &code[l][s..e])
        });
        let _ = write!(out, "{}:{} ", self.path, line + 1);
        if let Some(o) = owner {
            let _ = write!(out, "[{}] ", clip(o, 60));
        }
        let _ = writeln!(out, "{}", clip(signature.trim(), 110).trim_end_matches('{').trim_end());
    }

    /// The body of the definition, shortened when it is one of several.
    fn print(&self, out: &mut String, line: usize, name: &str, shown: usize) {
        let lines: Vec<&str> = self.text.lines().collect();
        let code: Vec<&str> = self.masked.lines().collect();
        if line >= code.len() || code.len() != lines.len() {
            return;
        }
        let mut end = body_end(&code, line, self.fam);
        if self.fam == Family::Indented {
            // A body can end in a docstring, whose lines are blank in the masked copy.
            let blank = (end + 1..code.len()).take_while(|&l| code[l].trim().is_empty());
            let text = |l: &usize| !lines[*l].trim().is_empty() && !lines[*l].trim_start().starts_with('#');
            end = blank.filter(text).last().unwrap_or(end);
        }
        let _ = writeln!(out, "{}:{}-{}", self.path, line + 1, end + 1);
        let body = &lines[line..=end];
        let (max_lines, max_bytes) = (MAX_BODY_LINES / shown, MAX_BODY_BYTES / shown);
        if (body.len() > max_lines || body.iter().map(|l| l.len() + 1).sum::<usize>() > max_bytes)
            && type_header(code[line], name, self.fam)
        {
            outline(out, body, &code[line..=end], line, self.fam, shown);
            return;
        }
        let from = out.len();
        for (n, l) in body.iter().enumerate() {
            if n == max_lines || out.len() - from > max_bytes {
                let _ = writeln!(out, "[{} more lines]", end + 1 - line - n);
                break;
            }
            out.push_str(clip(l, MAX_LINE));
            out.push('\n');
        }
    }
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

    fn strength(path: &str, line: &str, name: &str) -> u8 {
        let m = mask(line, path);
        find_words(&m, name).map(|at| def_strength(&m, at, at + name.len(), family(path))).max().unwrap_or(0)
    }

    #[test]
    fn prefilter_keeps_complete_words_and_lossy_names() {
        for (src, name) in [
            (b"fn preparse() {}\nfn parse_more() {}\nfn parse() {}".as_slice(), "parse"),
            (b"fn bad_\xff() {}", "bad_�"),
        ] {
            let mut defs = Vec::new();
            scan(Path::new("x.rs"), "x.rs", src, name, &Finder::new(name), None, &mut defs);
            assert_eq!(defs.len(), 1);
            assert_eq!(defs[0].line, src.split(|&b| b == b'\n').count() - 1);
        }
    }

    #[test]
    fn matches_stay_on_their_lines_after_skipped_hits() {
        let text = format!("use api::run;\r\n{}\r\n{}\r\n\r\nfn run() {{}}", "run ".repeat(600), "run(); ".repeat(30));
        let mut defs = Vec::new();
        scan(Path::new("x.rs"), "x.rs", text.as_bytes(), "run", &Finder::new("run"), None, &mut defs);
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 4);
    }

    #[test]
    fn kotlin_enum_entries_exclude_arguments_and_method_bodies() {
        let text = "enum class A { One, Two }\nenum class B(val id: Int) {\n    Three(ID),\n    Four(4);\n    fun five() {\n        call()\n    }\n}\nenum class C(val id: Int) { Five(\n    ARG\n) }";
        for (name, want) in
            [("Two", Some(0)), ("Three", Some(2)), ("Four", Some(3)), ("ID", None), ("call", None), ("ARG", None)]
        {
            let mut defs = Vec::new();
            scan(Path::new("x.kt"), "x.kt", text.as_bytes(), name, &Finder::new(name), None, &mut defs);
            assert_eq!(defs.first().map(|d| d.line), want, "{name}");
        }
    }

    #[test]
    fn chained_constructor_arguments_keep_the_owner() {
        let text = "class A(\n    val x: Int\n) : Base(build {\n    add(x)\n}.array()) {\n    fun run() {}\n}";
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(ancestors(&lines, 5).next(), Some(0));
        let mut defs = Vec::new();
        scan(Path::new("x.kt"), "x.kt", text.as_bytes(), "run", &Finder::new("run"), Some("A"), &mut defs);
        assert!(defs[0].owned);
        assert!(!is_tail("}.map() {"));
    }

    #[test]
    fn go_block_ends_before_a_long_slice() {
        let text = format!("const (\n\tX = 42\n)\nvar data = []int{{\n{}}}\n", "\tX,\n".repeat(250_000));
        let mut defs = Vec::new();
        let start = Instant::now();
        scan(Path::new("x.go"), "x.go", text.as_bytes(), "X", &Finder::new("X"), None, &mut defs);
        assert!(start.elapsed() < std::time::Duration::from_secs(8));
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].line, 1);
    }

    #[test]
    fn generic_constructors_rank_below_the_class() {
        assert_eq!(strength("A.java", "    public <T extends View> A(T t) {", "A"), VALUE);
        assert_eq!(strength("A.java", "    public <T extends View> List<T> views() {", "views"), SCOPE);
    }

    #[test]
    fn recognises_definitions() {
        for (path, line, name) in [
            ("a.rs", "pub(crate) async fn run<T>(x: T) {", "run"),
            ("a.rs", "macro_rules! bail {", "bail"),
            ("a.rs", "#[cfg(feature = \"same\")] pub fn same() {", "same"),
            ("a.rs", "pub struct Player;", "Player"),
            ("a.go", "func (s *Server) Serve(l net.Listener) error {", "Serve"),
            ("a.go", "type Server struct {", "Server"),
            ("a.go", "var client http.Client", "client"),
            ("a.kt", "    override suspend fun <T> String.load(id: T) = 1", "load"),
            ("a.kt", "fun <T, D : Comparable<D>> List<T>.sorted(", "sorted"),
            ("a.kt", "data class Song(val id: String)", "Song"),
            ("a.kt", "    private val cache: Map<String, Int> = mapOf()", "cache"),
            ("a.kt", "val Context.store by lazy {", "store"),
            ("a.kt", "  val afkTimeout", "afkTimeout"),
            ("a.kt", "  val cache get() = backing", "cache"),
            ("a.kt", "actual class Player actual constructor(", "Player"),
            ("A.java", "    private volatile Context context;", "context"),
            ("A.java", "    public List<? extends View> views = null;", "views"),
            ("A.java", "    public <T extends View> T find(int id) {", "find"),
            ("A.java", "    public Map<K, ? extends View> map() {", "map"),
            ("a.ts", "export default function App() {", "App"),
            ("a.ts", "const useThing = () => {", "useThing"),
            ("a.ts", "  async load<T>(id: string): Promise<T> {", "load"),
            ("a.ts", "  render() {", "render"),
            ("a.py", "    def parse(self, x):", "parse"),
            ("a.py", "class A(Base):", "A"),
            ("a.c", "#define MAX_LEN 10", "MAX_LEN"),
            ("a.c", "static int foo_bar(struct x *p)", "foo_bar"),
            ("a.c", "struct foo *bar(int x)", "bar"),
            ("a.c", "static void * alloc_buf(size_t n) {", "alloc_buf"),
            ("a.cc", "int & get_ref(int *p) {", "get_ref"),
            ("a.cc", "Widget&& take_widget() {", "take_widget"),
            ("a.cc", "int && get_rref(int *p) {", "get_rref"),
            ("a.cc", "    virtual const Foo * get_foo() const {", "get_foo"),
            ("a.c", "typedef void (*init_t)(void);", "init_t"),
            ("a.cc", "void Foo::bar(int x) {", "bar"),
            ("a.cc", "Widget::Widget(int x) {", "Widget"),
            ("a.cc", "enum class Mode : int {", "Mode"),
            ("A.java", "    public List<String> names() {", "names"),
            ("A.java", "    public static final String TAG = \"x\";", "TAG"),
            ("A.java", "public class A extends B {", "A"),
            ("a.sh", "deploy() {", "deploy"),
            ("A.java", "    public ScanInstance.Builder setMin(int a) {", "setMin"),
            ("a.ts", "  private when(x: number) {", "when"),
            ("a.rs", "    let mut total = 0;", "total"),
            ("a.ts", "type Foo = {", "Foo"),
            ("a.ts", "export type Foo<T> =", "Foo"),
            ("a.ts", "  render(): Node {", "render"),
            ("A.java", "    private static List<Integer> ids(String a) {", "ids"),
            ("A.java", "    public int delete(Uri uri) {", "delete"),
            ("A.java", "    public static <T> T await(Task<T> t) throws A,", "await"),
            ("a.cc", "Widget::Widget(int x) : a(x),", "Widget"),
            ("a.cc", "    int && ns_get(int *p) {", "ns_get"),
        ] {
            assert!(strength(path, line, name) >= VALUE, "{line}");
        }
    }

    #[test]
    fn rejects_uses() {
        for (path, line, name) in [
            ("a.rs", "    return parse(x);", "parse"),
            ("a.rs", "    let y = parse(x);", "parse"),
            ("a.rs", "// fn parse()", "parse"),
            ("a.rs", "    parse(x);", "parse"),
            ("a.rs", "use foo::parse;", "parse"),
            ("a.rs", "    e.write(\"pub fn parse() {\");", "parse"),
            ("a.rs", "fn other(x: Song) {", "Song"),
            ("a.ts", "import type { Song } from './song'", "Song"),
            ("a.ts", "    if (parse(x)) {", "parse"),
            ("a.go", "package main", "main"),
            ("a.kt", "class A : Song() {", "Song"),
            ("a.kt", "        LaunchedEffect(mode) {", "LaunchedEffect"),
            ("a.kt", "    val src: Rect = Rect.make(1)", "Rect"),
            ("a.kt", "fun String?.isUrl(): Boolean = true", "String"),
            ("a.kt", "fun List<Song>.titles() = map { it.title }", "List"),
            ("a.kt", "    val error by viewModel.shared.errorMessage", "errorMessage"),
            ("a.kt", "        return@let null", "null"),
            ("A.java", "public class A implements Parcelable {", "Parcelable"),
            ("A.java", "class A extends Base {", "Base"),
            ("A.java", "    private final Context context;", "Context"),
            ("A.java", "    public abstract byte[] digest();", "byte"),
            ("A.java", "    public Map<String, byte[]> cookies() {", "byte"),
            ("A.java", "    private Context context;", "Context"),
            ("a.c", "struct Name actual;", "Name"),
            ("A.java", "    private static List<Integer> ids(String a) {", "List"),
            ("A.java", "    public static final String TAG = \"x\";", "String"),
            ("a.c", "struct foo *bar(int x)", "foo"),
            ("a.c", "    struct foo x;", "foo"),
            ("a.c", "    && ec_tell(&dec) + 17", "ec_tell"),
            ("a.c", "    ready && check(s)", "check"),
            ("a.c", "    x = a * check(s)", "check"),
            ("a.c", "    * check(s)", "check"),
            ("a.c", "    4 * transform(x),", "transform"),
            ("a.c", "    size * transform(x),", "transform"),
            ("a.c", "        a * check_mul(b)", "check_mul"),
            ("a.c", "    ORDER * sizeof( int ) );", "sizeof"),
            ("a.ps1", "function Get-FreePort([int]$port) {", "Get"),
            ("a.py", "x = 1  # def parse(", "parse"),
            ("a.py", "for record in log:", "in"),
            ("a.rs", "fn outline(out: &mut String, lines: &[&str]) {", "String"),
            ("a.calx", "fn hotbar(network: mut Network, on: bool) {", "Network"),
            ("a.calx", "    network: mut Network,", "Network"),
            ("a.ts", "  if (x) {", "if"),
            ("a.tsx", "\ttype Foo,", "Foo"),
            ("a.tsx", "\tuseEffect(() => {", "useEffect"),
            ("a.ts", "  fetch(`/a/${b}`,", "fetch"),
            ("a.ts", "  test('a', () => {", "test"),
            ("a.rs", "    String::from_utf8(out)", "from_utf8"),
            ("a.rs", "    std::thread::scope(|s| {", "scope"),
            ("a.calx", "    Box::new(x)?", "new"),
        ] {
            assert_eq!(strength(path, line, name), 0, "{line}");
        }
    }

    #[test]
    fn finds_body_end() {
        for (path, text, want) in [
            ("a.rs", "fn a() {\n  let x = '{';\n  \"}\";\n}\nfn b() {}", 3),
            ("a.rs", "fn f<'a>(x: &'a str) {\n  y\n}\nz", 2),
            ("a.rs", "struct A;\nstruct B {}", 0),
            ("a.rs", "pub fn f(\n    x: i32,\n)\n-> i32\n{\n  1\n}\nx", 6),
            ("a.py", "def a():\n    x = 1\n\n    return x\n\ndef b():", 3),
            ("a.py", "def a(x={}, y='}'):\n    s = \"\"\"\ncol0\n\"\"\"\n    return s\nb = 1", 4),
            ("a.py", "def a(\n    x,\n):\n    return x\nb = 1", 3),
            ("a.py", "    def a(self):\n        emit(\"\"\"body\ntext\n\"\"\")\n        return 1\n    def b(self):", 4),
            ("a.rb", "def a\n  1\nend\ndef b", 2),
            ("a.c", "int a(int x,\n      int y)\n{\n  return 1; /* } */\n}\nint b;", 4),
            ("a.kt", "val a = 1\nval b = 2", 0),
            ("a.kt", "class A(\n    val x: Int,\n) : B(),\n    C,\n    D {\n  x\n}\ny", 6),
            ("a.java", "class A implements B,\n    C {\n  x;\n}\ny", 3),
            ("a.java", "sealed class A extends B\n    permits C {\n  int x;\n}\ny", 3),
            ("a.java", "class A extends X implements\n    B,\n    C\n{\n  x;\n}\ny", 5),
            ("a.java", "void f() throws\n    B,\n    C\n{\n  x;\n}\ny", 5),
            ("a.kt", "const val A = 1\nconst val B = 2\nconst val C = 3", 0),
            ("a.kt", "    val a: Int,\n    val b: Int,\n) {\n  x\n}", 0),
            ("a.go", "\tMax = 5\n)\nfunc a() {}", 0),
            ("a.kt", "abstract fun a(): Int\noverride fun b() = 1", 0),
            ("a.cc", "int A::size()\n    const\n{\n  return 1;\n}\nint x;", 4),
            (
                "a.kt",
                "fun a(k: String) =\n    b\n        .find {\n            it\n        }.takeIf { it > 0 }\n        ?.let { c }\n\nfun d() {}",
                5,
            ),
            ("a.kt", "fun a() = if (x) {\n  1\n} else {\n  2\n}\nval b = 1", 4),
            ("a.tsx", "export function A({ x }: { x: T[] }) {\n  return 1\n}\nfoo", 2),
            ("a.ts", "const f = (x: { a: 1 }): { b: 2 } => {\n  return 'a } b'\n}\nfoo", 2),
            ("a.ts", "type A =\n  | { t: 1 }\n  | { t: 2 };\nfoo", 2),
            ("a.ts", "async function g(\n  id: string,\n): Promise<\n  | { a: 1 }\n  | null\n> {\n  x();\n}\nfoo", 7),
            ("a.ts", "type State =\n  | { a: 1 }\n  /** Note. */\n  | { b: 1 }\n  | { c: 1 };\nfoo", 4),
            ("a.c", "int f(int x)\n// Note.\n{\n  a();\n}\nint g;", 4),
            ("a.kt", "val a = 1\n\n// Note.\nval b = 2", 0),
            ("a.sh", "f() {\n  a \"$(b \"c\")\"\n}\ng() {\n}", 2),
            ("a.sh", "local s=0\n{ a; }", 0),
            ("a.calx", "let x = f(1)\n\n// Note.\n{\n  a()\n}", 0),
            ("a.kt", "  val a: Boolean\n    // Note.\n    get() = b\n\n  val c = 1", 2),
            ("a.kt", "val x = 1\nwith(b) {\n  a()\n}", 0),
            ("a.ts", "  handle() {\n    return 1;\n  }\n                          \n  catchError() {\n  }", 2),
            ("a.kt", "val s =\n    \"\"\"\n    a }\n\n    b\n    \"\"\"\n\n// Note.\nval b = 1", 5),
            ("a.kt", "val f = \"\"\"\n a\n\"\"\".trimIndent()\nval b = 1", 2),
            ("a.java", "static final String S = \"\"\"\n  a\n\n  b\n  \"\"\";\nint x;", 4),
            ("a.kt", "    var a: (() -> Unit)?\n    // Note.\n    var b: Int?\n\n", 0),
            ("a.cc", "W::W(int x)\n    : a_(x),\n      b_(y)\n{\n    i();\n}\nint x;", 5),
            ("a.cc", "W::W(int x) :\n    a_(x),\n    b_(y) {\n    i();\n}\nint x;", 4),
            ("a.go", "const A = `a\nb`\n\nconst B = `c\nd`", 1),
            ("a.ts", "const A = `a\n`;\n\nconst B = `c\nd`;", 1),
            ("a.kt", "val x = 1\nwith = 3", 0),
            ("a.cc", "W::W(int x) : a_(x),\n    b_(y) {\n    i();\n}\nint x;", 3),
            ("a.calx", "const B: str = ##\"\n{ \"a\" }\n\"##\nconst C = 1", 2),
            ("a.go", "func f(d <-chan struct{}) interface{} {\n\treturn 1\n}\nx", 2),
            ("a.java", "public class A\n    extends B {\n  int x;\n}\nx", 3),
        ] {
            let m = mask(text, path);
            assert_eq!(body_end(&m.lines().collect::<Vec<_>>(), 0, family(path)), want, "{text}");
        }
    }

    #[test]
    fn large_type_shows_direct_members_past_the_body_limit() {
        let dir = tempfile::tempdir().unwrap();
        let padding = "        work()\n".repeat(90);
        let source = format!(
            "\nclass Reader {{\n    val ready = true\n    fun start() {{\n{padding}    }}\n    fun stop(\n        why: String = \"}}\"\n    ): Boolean = true\n}}\n"
        );
        std::fs::write(dir.path().join("Reader.kt"), source).unwrap();
        let out = definition(dir.path(), "Reader", Instant::now() + std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(
            out,
            "Reader.kt:2-99\nclass Reader {\n3: val ready\n4: fun start()\n96: fun stop(why: String = \"}\"): Boolean"
        );
        assert!(!type_header("fun start() {", "start", Family::Kotlin));
        assert!(!type_header("struct Reader *make(void) {", "make", Family::TypeFirst));
    }

    #[test]
    fn outline_skips_nested_python_definitions() {
        let code =
            ["class Player:", "    def play(self):", "        def nested():", "            pass", "    enabled = True"];
        let mut out = String::new();
        outline(&mut out, &code, &code, 10, Family::Indented, 1);
        assert_eq!(out, "class Player:\n12: def play(self):\n15: enabled\n");
    }

    #[test]
    fn labels_the_open_block() {
        let text = "class A {\n  fun closed() = 1\n\n  val x by lazy {\n    use(y)\n  }\n  fun open(\n    a: Int,\n  ) {\n    use(z)\n  }\n}";
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(enclosing(&lines, 4, Family::Kotlin), Some(0));
        assert_eq!(enclosing(&lines, 9, Family::Kotlin), Some(6));
        let java = [
            "class A {",
            "  static final int X = 1;",
            "  private static List<Integer> f(int a) {",
            "    use(a);",
            "  }",
        ];
        assert_eq!(enclosing(&java, 3, Family::TypeFirst), Some(2));
        assert_eq!(enclosing(&java, 1, Family::TypeFirst), Some(0));
        // A blanked comment above a function, after a one-line function.
        let go = ["func a() bool { return b }", "", "                              ", "func c() {", "\tx()", "}"];
        assert_eq!(enclosing(&go, 2, Family::Go), Some(3));
        let tsx = ["export function D({", "  a,", "}: {", "  a: X", "}) {", "  use(a)", "}"];
        assert_eq!(enclosing(&tsx, 5, Family::Script), Some(0));
    }
}

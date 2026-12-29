//! Blanks out strings and comments, so later rules only see code.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// C, C++, Java, C# and other languages that write the return type before the name.
    TypeFirst,
    Script,
    Go,
    Kotlin,
    /// Blocks are set by indentation or `end`.
    Indented,
    Shell,
    /// Prose and data, where a definition is only quoted.
    Text,
    Other,
}

pub fn family(path: &str) -> Family {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.').map_or("", |x| x.1).to_ascii_lowercase().as_str() {
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "inc" | "ipp" | "java" | "cs" | "m" | "mm"
        | "dart" | "aidl" | "hal" | "groovy" | "proto" | "glsl" | "vert" | "frag" | "comp" | "vsh" | "fsh" | "hlsl"
        | "metal" | "cu" => Family::TypeFirst,
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "mts" | "cts" | "vue" | "svelte" => Family::Script,
        "go" => Family::Go,
        "kt" | "kts" => Family::Kotlin,
        "py" | "pyi" | "rb" | "ex" | "exs" | "lua" | "nim" | "jl" => Family::Indented,
        "sh" | "bash" | "zsh" | "fish" | "mk" | "cmake" | "pl" | "pm" => Family::Shell,
        "md" | "mdx" | "txt" | "rst" | "adoc" | "json" | "jsonl" | "xml" | "html" | "yml" | "yaml" | "toml" | "csv"
        | "patch" | "diff" | "log" | "css" | "scss" | "po" | "svg" | "lsdump" | "ini" | "properties" => Family::Text,
        _ => Family::Other,
    }
}

/// Fills strings that span lines. It counts as whitespace, like the spaces that replace everything else.
pub const STRING_LINE: u8 = b'\x0c';

/// A copy of `text` with the inside of strings and comments replaced by spaces. Offsets and lines are unchanged.
pub fn mask(text: &str, path: &str) -> String {
    let fam = family(path);
    if fam == Family::Text {
        return text.to_string();
    }
    let ext = path.rsplit_once('.').map_or("", |x| x.1).to_ascii_lowercase();
    let ext = ext.as_str();
    let hash = matches!(fam, Family::Shell)
        || matches!(ext, "py" | "pyi" | "rb" | "ex" | "exs" | "nim" | "jl" | "php" | "nix" | "r");
    let dashes = matches!(ext, "lua" | "sql" | "hs");
    let slashes = !hash && !dashes || ext == "php";
    let single = matches!(fam, Family::Script | Family::Indented | Family::Shell)
        || matches!(ext, "php" | "sql" | "dart" | "groovy");
    let triple = matches!(
        ext,
        "py" | "pyi" | "kt" | "kts" | "java" | "scala" | "swift" | "groovy" | "dart" | "ex" | "exs" | "jl"
    );
    let templates = matches!(ext, "kt" | "kts" | "dart" | "groovy");
    let slash_quotes = slashes && !hash && !matches!(fam, Family::Script | Family::Go);
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let mut regex = RegexScan::default();
    let mut i = 0;
    while i < b.len() {
        // Most source bytes cannot start a string or comment.
        if slash_quotes {
            let Some(skip) = memchr::memchr3(b'/', b'"', b'\'', &b[i..]) else { break };
            i += skip;
        }
        let c = b[i];
        let next = b.get(i + 1).copied().unwrap_or(0);
        let quote = c == b'"' || c == b'\'' && single;
        // Each arm gives the range to blank and where to go on.
        let (from, to, resume) = if slashes && c == b'/' && next == b'/' || dashes && c == b'-' && next == b'-' {
            let e = line_end(b, i);
            (i, e, e)
        } else if slashes && c == b'/' && next == b'*' {
            let e = comment_end(b, i + 2, matches!(ext, "rs" | "kt" | "kts" | "swift"));
            (i, e, e)
        } else if fam == Family::Script && c == b'/' && regex_starts(b, i, &mut regex) {
            let e = regex_end(b, i, &mut regex);
            e.map_or((i, i, i + 1), |e| (i + 1, e, e + 1))
        } else if c == b'"' && ext == "cs" && verbatim(b, i) {
            let e = verbatim_end(b, i);
            (i + 1, e, e + 1)
        } else if hash && c == b'#' && (i == 0 || b[i - 1].is_ascii_whitespace()) {
            let e = line_end(b, i);
            (i, e, e)
        } else if templates && (c == b'"' || c == b'\'' && ext == "dart") {
            let width = quote_width(b, i);
            let e = template_end(b, i, width, fam == Family::Kotlin, &mut regex);
            (i + width, if width == 3 { e + 3 } else { e }, e + width)
        } else if ext == "cs" && b[i..].starts_with(b"\"\"\"") {
            // A C# raw string closes with as many quotes as it opens with.
            let width = b[i..].iter().take_while(|&&q| q == b'"').count();
            let e = find(b, i + width, &b[i..i + width]).map_or(b.len(), |e| e + width);
            (i + width, e, e)
        } else if triple && quote && next == c && b.get(i + 2) == Some(&c) {
            let mut e = find(b, i + 3, &[c; 3]).unwrap_or(b.len());
            // A Java text block may end with an escaped quote just before the delimiter.
            while ext == "java" && e < b.len() && b[..e].iter().rev().take_while(|&&q| q == b'\\').count() % 2 == 1 {
                e = find(b, e + 1, &[c; 3]).unwrap_or(b.len());
            }
            // The closing quotes may sit left of the code, so they must not look like the end of a block.
            (i + 3, (e + 3).min(b.len()), (e + 3).min(b.len()))
        } else if c == b'"' && matches!(ext, "rs" | "calx") && raw_hashes(b, i, ext == "calx").is_some() {
            let mut close = vec![b'"'];
            close.resize(raw_hashes(b, i, ext == "calx").unwrap_or(0) + 1, b'#');
            let mut e = find(b, i + 1, &close).unwrap_or(b.len());
            // `"#{name}` in Calx is a quote and then an interpolated value.
            while ext == "calx" && b.get(e + close.len()) == Some(&b'{') {
                e = find(b, e + close.len(), &close).unwrap_or(b.len());
            }
            // As above, but only when the closing mark is on a line of its own.
            let after = (e + close.len()).min(b.len());
            let lines = memchr::memchr(b'\n', &b[i..e]).is_some();
            (i + 1, if lines { after } else { e }, after)
        } else if quote {
            let e = string_end(b, i, ext == "rs" || fam == Family::Shell);
            (i + 1, e, e + 1)
        } else if c == b'`' && matches!(fam, Family::Script | Family::Go) {
            let e = if fam == Family::Go {
                memchr::memchr(c, &b[i + 1..]).map_or(b.len(), |at| i + 1 + at)
            } else {
                template_end(b, i, 1, false, &mut regex)
            };
            (i + 1, e, e + 1)
        } else if c == b'\'' {
            // A character such as '{'. Anything else is a Rust lifetime or an apostrophe.
            let e = if next == b'\\' {
                find(&b[..b.len().min(i + 12)], i + 3, b"'")
            } else {
                find(&b[..b.len().min(i + 6)], i + 2, b"'")
            };
            let one = e.filter(|&e| next == b'\\' || text.get(i + 1..e).is_some_and(|s| s.chars().count() == 1));
            one.map_or((i, i, i + 1), |e| (i + 1, e, e + 1))
        } else {
            (i, i, i + 1)
        };
        let (from, to) = (from.min(b.len()), to.min(b.len()));
        // Text in a string over several lines belongs to the definition around it, unlike a comment below it.
        let string = matches!(c, b'"' | b'\'' | b'`') && memchr::memchr(b'\n', &b[from..to.max(from)]).is_some();
        // Its closing mark may stand at the start of a line and must not look like code there.
        let to = if string { resume.min(b.len()) } else { to };
        for x in &mut out[from..to.max(from)] {
            if *x != b'\n' {
                *x = if string { STRING_LINE } else { b' ' };
            }
        }
        i = resume;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

#[derive(Default)]
struct RegexScan {
    checked: usize,
    markup: bool,
    failed_until: usize,
}

/// True when a slash at `i` starts a regular expression and does not divide.
fn regex_starts(b: &[u8], i: usize, scan: &mut RegexScan) -> bool {
    let before = b[..i].trim_ascii_end();
    let Some(&last) = before.last() else { return true };
    // In markup, a slash after a tag is text. After `=>` it is not.
    if last == b'>' && !before.ends_with(b"=>") {
        // Slashes arrive in order, even inside template expressions.
        if let Some(n) = memchr::memrchr2(b'\n', b'<', &before[scan.checked..]) {
            let at = scan.checked + n;
            scan.markup = before[at] == b'<' && matches!(before[at + 1], b'a'..=b'z' | b'A'..=b'Z' | b'/' | b'>');
        }
        scan.checked = before.len();
        return !scan.markup;
    }
    if b"(,=[!&|?:;{}+-*%~^<>".contains(&last) {
        // `</div>` and `<br/>` are markup.
        return !(last == b'<' && before.len() == i);
    }
    let word = before.iter().rev().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$')).count();
    [&b"return"[..], b"case", b"in", b"of", b"typeof", b"void", b"throw", b"yield", b"await"]
        .contains(&&before[before.len() - word..])
}

/// The slash that closes a regular expression on the same line.
fn regex_end(b: &[u8], open: usize, scan: &mut RegexScan) -> Option<usize> {
    let mut class = false;
    let mut i = open + 1;
    while i < b.len() && b[i] != b'\n' {
        match b[i] {
            b'\\' => i += 1,
            // Either bracket restores the same class state as the earlier failed scan.
            b'[' | b']' if i < scan.failed_until => return None,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => return Some(i),
            _ => {}
        }
        i += 1;
    }
    scan.failed_until = i;
    None
}

/// True for the quote of a C# string such as `@"..."` or `$@"..."`, which may span lines.
fn verbatim(b: &[u8], quote: usize) -> bool {
    b[..quote].ends_with(b"@") || b[..quote].ends_with(b"@$")
}

/// The quote that closes a C# verbatim string, where `""` stands for one quote.
fn verbatim_end(b: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    while let Some(at) = memchr::memchr(b'"', &b[i.min(b.len())..]) {
        i += at;
        if b.get(i + 1) != Some(&b'"') {
            return i;
        }
        i += 2;
    }
    b.len()
}

fn line_end(b: &[u8], i: usize) -> usize {
    memchr::memchr(b'\n', &b[i..]).map_or(b.len(), |n| i + n)
}

fn find(b: &[u8], from: usize, what: &[u8]) -> Option<usize> {
    memchr::memmem::find(b.get(from..)?, what).map(|n| from + n)
}

/// How many `#` a raw string opens with. Calx leaves out the `r` of Rust.
fn raw_hashes(b: &[u8], quote: usize, calx: bool) -> Option<usize> {
    let n = b[..quote].iter().rev().take_while(|&&c| c == b'#').count();
    let before = b[..quote - n].last();
    // Calx strings hold code, as in `"{if a { "#" } else { "" }}"`, where a `#` follows a quote.
    let bare = calx && n > 0 && before.is_none_or(|c| c.is_ascii_whitespace() || b"([{,=".contains(c));
    (before == Some(&b'r') || bare).then_some(n)
}

fn comment_end(b: &[u8], mut i: usize, nested: bool) -> usize {
    let mut depth = 1;
    while i + 1 < b.len() {
        match (b[i], b[i + 1]) {
            (b'/', b'*') if nested => depth += 1,
            (b'*', b'/') => {
                depth -= 1;
                if depth == 0 {
                    return i + 2;
                }
            }
            _ => {
                i += 1;
                continue;
            }
        }
        i += 2;
    }
    b.len()
}

/// Consume unterminated multiline literals through EOF so later lines never rescan the same suffix.
fn string_end(b: &[u8], open: usize, multiline: bool) -> usize {
    let mut i = open + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 1,
            b'\n' if !multiline => return i,
            c if c == b[open] => return i,
            _ => {}
        }
        i += 1;
    }
    b.len()
}

fn quote_width(b: &[u8], i: usize) -> usize {
    if b[i] != b'`' && b[i..].starts_with(&[b[i]; 3]) { 3 } else { 1 }
}

/// Track nested templates iteratively so deeply nested input cannot overflow the call stack.
fn template_end(b: &[u8], open: usize, mut width: usize, kotlin: bool, regex: &mut RegexScan) -> usize {
    let quote = b[open];
    // Each expression remembers the enclosing delimiter width and its own brace depth.
    let mut expressions = Vec::new();
    let mut i = open + width;
    while i < b.len() {
        let c = b[i];
        if width != 0 {
            if c == b'\\' && width == 1 {
                i += 2;
            } else if c == b'$' && b.get(i + 1) == Some(&b'{') {
                expressions.push((width, 0usize));
                width = 0;
                i += 2;
            } else if c == quote && (width == 1 || quote_width(b, i) == 3) || c == b'\n' && width == 1 && quote != b'`'
            {
                // Kotlin keeps extra quotes before the closing triple as part of the string.
                if width == 3 && kotlin {
                    while b.get(i + 3) == Some(&quote) {
                        i += 1;
                    }
                }
                if expressions.is_empty() {
                    return i;
                }
                i += width;
                width = 0;
            } else {
                i += 1;
            }
        } else if let Some((outer, depth)) = expressions.last_mut() {
            match c {
                b'{' => *depth += 1,
                b'}' if *depth == 0 => {
                    width = *outer;
                    expressions.pop();
                }
                b'}' => *depth -= 1,
                c if c == quote => {
                    width = quote_width(b, i);
                    i += width;
                    continue;
                }
                b'"' | b'\'' => i = string_end(b, i, false),
                b'/' if b.get(i + 1) == Some(&b'/') => i = line_end(b, i),
                b'/' if b.get(i + 1) == Some(&b'*') => {
                    i = comment_end(b, i + 2, quote != b'`');
                    continue;
                }
                b'/' if quote == b'`' && regex_starts(b, i, regex) => i = regex_end(b, i, regex).unwrap_or(i),
                _ => {}
            }
            i += 1;
        }
    }
    b.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(path: &str, text: &str, want: &str) {
        assert_eq!(mask(text, path).replace(char::from(STRING_LINE), " "), want, "{path}: {text}");
    }

    #[test]
    fn blanks_strings_and_comments() {
        check("a.rs", "f(\"a{\", '{', '\\'', x) // }", "f(\"  \", ' ', '  ', x)     ");
        check("a.rs", "fn f<'a>(x: &'a str)", "fn f<'a>(x: &'a str)");
        check("a.rs", "r#\"a\"}\"# {", "r#\"   \"# {");
        check("a.c", "a /* }\n } */ b", "a     \n      b");
        check("a.py", "x = 'a}' # {\n'''\n}\n'''", "x = '  '    \n'''\n \n   ");
        check("a.ts", "`a${b ? `}` : '}'}c` {", "`                  ` {");
        check("a.kt", "\"\"\"\n\"}\n\"\"\" }", "\"\"\"\n  \n    }");
        check("a.js", "it's {\n'x}'", "it'   \n'  '");
        check("a.md", "it's {", "it's {");
        let nested = "x = \"{if a { \"#\" } else { \"\" }}\"\nfn f() {\n}";
        assert!(mask(nested, "a.calx").ends_with("\nfn f() {\n}"));
        check("a.calx", "#\"{a:\"#{b}\"}\"# {", "#\"          \"# {");
        check("a.ts", "x = /[`/{]+/g; {", "x = /      /g; {");
        check("a.ts", "s.replace(/[\",]/, a) {", "s.replace(/    /, a) {");
        check("a.ts", "a / b / c; {", "a / b / c; {");
        check("a.ts", "o > /[}]/.exec(t) {", "o > /   /.exec(t) {");
        check("a.ts", "`${s.replace(/\"/g, 1)}` {", "`                     ` {");
        check("a.tsx", "<b>{x}</b><br/> `a`", "<b>{x}</b><br/> ` `");
        check("a.tsx", "<b>{x}</b> / <a href=\"/d\">", "<b>{x}</b> / <a href=\"  \">");
        check("a.cs", "\"\"\"\"\n \"\"\" }\n\"\"\"\" {", "\"\"\"\"\n      \n     {");
        check("a.cs", "x = @\"a\\\"; {", "x = @\"  \"; {");
        check("a.cs", "$@\"}\n\"\"}\" {", "$@\" \n     {");
    }

    #[test]
    fn shorter_runs_of_quotes_do_not_end_a_raw_string() {
        let quotes = "\"".repeat(32_768);
        let text = format!("{quotes}a{}b{quotes} after", &quotes[1..]);
        assert_eq!(mask(&text, "x.cs"), format!("{quotes}{} after", " ".repeat(2 * quotes.len() + 1)));
    }

    #[test]
    fn slashes_after_markup_and_unclosed_regexes() {
        check("x.ts", "<b> / > / > /\nx > /z/ > /x/", "<b> / > / > /\nx > / / > / /");
        check("x.ts", "=/[=/x/=/[=/y/", "=/[=/ /=/[=/ /");
        check("x.ts", "=/[=/[=/[\n=/[a]/", "=/[=/[=/[\n=/   /");
        let text = "/[=".repeat(100_000);
        check("x.ts", &text, &text);
    }

    #[test]
    fn quotes_before_triple_delimiters_keep_the_rest_of_the_line() {
        for (path, text) in [("a.kt", r#"Regex("""capture"""").find(s)"#), ("A.java", "@Note(\"\"\"\nend\\\"\"\"\")")] {
            assert!(mask(text, path).ends_with(')'), "{path}: {text}");
        }
    }

    #[test]
    fn expressions_can_span_lines_inside_templates() {
        for path in ["a.kt", "a.kts", "a.dart", "a.groovy"] {
            for quote in ["\"", "\"\"\""] {
                let text =
                    format!("{quote}${{format(\n  \"${{if (x) \"}}\" else \"{{\"}}\", // }}\n)}}{quote} + after");
                let masked = mask(&text, path);
                assert!(masked.ends_with(" + after"), "{path}: {masked}");
                assert!(!masked.contains(['{', '}', '(', ')']), "{path}: {masked}");
                assert_eq!(masked.lines().count(), 3);
            }
            check(path, "\"oops\nnext()", "\"    \nnext()");
        }
    }

    #[test]
    fn unterminated_multiline_literals_scan_once() {
        for (path, text) in [("a.ts", "`${\n".repeat(240_000)), ("a.rs", "\\\"\n".repeat(320_000))] {
            let start = std::time::Instant::now();
            let masked = mask(&text, path);
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "{path}");
            assert!(masked.lines().skip(1).all(|line| line.trim().is_empty()));
        }
    }

    #[test]
    fn nested_comments_hide_definitions_only_in_languages_that_support_them() {
        let text = "/* a /* b */ fn greet() {} */ fn visible() {}";
        for path in ["a.rs", "a.kt", "a.kts", "a.swift"] {
            let start = std::time::Instant::now();
            assert_eq!(mask(text, path).trim(), "fn visible() {}");
            let deep = format!("{}{}ok", "/*".repeat(200_000), "*/".repeat(200_000));
            assert_eq!(mask(&deep, path).trim(), "ok");
            assert!(start.elapsed() < std::time::Duration::from_secs(5));
        }
        assert_eq!(mask(text, "a.c").trim(), "fn greet() {} */ fn visible() {}");
    }

    #[test]
    fn keeps_length_on_odd_input() {
        for path in ["a.cs", "a.rs", "a.py", "a.ts", "a.go", "a.kt", "a.c", "a.sh", "a.lua"] {
            for text in [
                "\"",
                "'",
                "`",
                "`${",
                "`${`",
                "/*",
                "r#\"",
                "'''",
                "\"\\",
                "'\\",
                "ż'ó'\"ł",
                "@\"",
                "/",
                "/[",
                "=/\\",
                "@\"\"",
                "#",
                "//",
                "`${\"",
                "'ż'",
            ] {
                assert_eq!(mask(text, path).len(), text.len(), "{path}: {text}");
            }
        }
    }
}

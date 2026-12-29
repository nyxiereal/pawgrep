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

/// A copy of `text` with the inside of strings and comments replaced by spaces. Offsets and lines are unchanged.
pub fn mask(text: &str, path: &str) -> String {
    let fam = family(path);
    if fam == Family::Text {
        return text.to_string();
    }
    let ext = path.rsplit_once('.').map_or("", |x| x.1);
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
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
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
        } else if hash && c == b'#' && (i == 0 || b[i - 1].is_ascii_whitespace()) {
            let e = line_end(b, i);
            (i, e, e)
        } else if triple && quote && next == c && b.get(i + 2) == Some(&c) {
            let e = find(b, i + 3, &[c; 3]).unwrap_or(b.len());
            // The closing quotes may sit left of the code, so they must not look like the end of a block.
            (i + 3, (e + 3).min(b.len()), (e + 3).min(b.len()))
        } else if c == b'"' && ext == "rs" && raw_hashes(b, i).is_some() {
            let mut close = vec![b'"'];
            close.resize(raw_hashes(b, i).unwrap_or(0) + 1, b'#');
            let e = find(b, i + 1, &close).unwrap_or(b.len());
            (i + 1, e, (e + close.len()).min(b.len()))
        } else if quote {
            let e = string_end(b, i, ext == "rs" || fam == Family::Shell);
            (i + 1, e, e + 1)
        } else if c == b'`' && matches!(fam, Family::Script | Family::Go) {
            let e = template_end(b, i, fam == Family::Script);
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
        for x in &mut out[from.min(b.len())..to.min(b.len())] {
            if *x != b'\n' {
                *x = b' ';
            }
        }
        i = resume;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

fn line_end(b: &[u8], i: usize) -> usize {
    b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |n| i + n)
}

fn find(b: &[u8], from: usize, what: &[u8]) -> Option<usize> {
    b.get(from..)?.windows(what.len()).position(|w| w == what).map(|n| from + n)
}

fn raw_hashes(b: &[u8], quote: usize) -> Option<usize> {
    let n = b[..quote].iter().rev().take_while(|&&c| c == b'#').count();
    (b[..quote - n].last() == Some(&b'r')).then_some(n)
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

/// Where a backtick string closes, stepping over `${...}` and any strings nested in it.
fn template_end(b: &[u8], open: usize, nested: bool) -> usize {
    // One entry per open `${`, holding its brace depth. The text of a template is on top when `text` is true.
    let mut depths: Vec<u32> = Vec::new();
    let mut text = true;
    let mut i = open + 1;
    while i < b.len() {
        match (text, b[i]) {
            (true, b'\\') if nested => i += 1,
            (true, b'`') if depths.is_empty() => return i,
            (true, b'`') => text = false,
            (true, b'$') if nested && b.get(i + 1) == Some(&b'{') => {
                depths.push(0);
                text = false;
                i += 1;
            }
            (false, b'{') => *depths.last_mut().unwrap_or(&mut 0) += 1,
            (false, b'}') => match depths.last_mut() {
                Some(0) | None => {
                    depths.pop();
                    text = true;
                }
                Some(d) => *d -= 1,
            },
            (false, b'`') => text = true,
            (false, b'"' | b'\'') => i = string_end(b, i, false),
            _ => {}
        }
        i += 1;
    }
    b.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(path: &str, text: &str, want: &str) {
        assert_eq!(mask(text, path), want, "{path}: {text}");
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
        for path in ["a.rs", "a.py", "a.ts", "a.go", "a.kt", "a.c", "a.sh", "a.lua"] {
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

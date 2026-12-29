//! Splitting source text into search terms. The live scan and the index share these rules.

/// Validate ordinary source with the UTF-8 fast path. Keep lossy replacement for malformed files.
pub fn source(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => std::borrow::Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(bytes),
    }
}

const STOP: &[&str] = &[
    "a", "about", "all", "an", "and", "any", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from", "get",
    "has", "have", "how", "in", "into", "is", "it", "its", "no", "not", "of", "on", "or", "that", "the", "their",
    "then", "there", "these", "this", "to", "vs", "was", "we", "what", "when", "where", "which", "who", "why", "will",
    "with",
];

/// Terms past this count add noise and scan time, not precision.
pub const MAX_TERMS: usize = 32;
/// Longer words and word parts are hashes and encoded data.
pub const MAX_WORD: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    pub text: String,
    /// A whole multi-part identifier such as `DefaultStreamResolver`, matched exactly.
    pub compound: bool,
}

pub fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Length of the non-ASCII punctuation or space at `i`, such as a byte order mark or a curly quote, and 0 for a letter.
pub fn separator(b: &[u8], i: usize) -> usize {
    match b[i..] {
        // Latin-1 signs, except the letters among them.
        [0xc2, c, ..] if (0xa0..=0xbf).contains(&c) && !matches!(c, 0xaa | 0xb5 | 0xba) => 2,
        // Quotes, dashes, spaces and ellipses. Zero-width joiners occur inside words.
        [0xe2, 0x80, c, ..] if !matches!(c, 0x8c | 0x8d) => 3,
        // CJK commas, full stops and brackets.
        [0xe3, 0x80, 0x80..=0x82 | 0x88..=0x91, ..] | [0xef, 0xbb, 0xbf, ..] => 3,
        _ => 0,
    }
}

fn after_separator(b: &[u8], i: usize) -> bool {
    (2..=3).any(|n| i >= n && separator(b, i - n) == n)
}

/// True when the character before `i` cannot belong to the same identifier.
pub fn word_starts(b: &[u8], i: usize) -> bool {
    i == 0 || !is_word(b[i - 1]) || b[i - 1] >= 0x80 && after_separator(b, i)
}

/// True when no identifier continues at `i`.
pub fn word_ends(b: &[u8], i: usize) -> bool {
    b.get(i).is_none_or(|&c| !is_word(c) || c >= 0x80 && separator(b, i) > 0)
}

/// Reduce an ASCII lowercase word so that `resolve`, `resolver` and `resolving` compare equal.
pub fn stem(word: &str) -> &str {
    if !word.is_ascii() {
        return word;
    }
    let mut w = word;
    if w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") && !w.ends_with("us") {
        w = &w[..w.len() - 1];
    }
    for suffix in ["ing", "ed", "er", "or"] {
        if let Some(s) = w.strip_suffix(suffix)
            && s.len() >= 4
        {
            w = s;
            break;
        }
    }
    if w.len() > 4 {
        w = w.strip_suffix('e').unwrap_or(w);
    }
    w
}

/// True when a camelCase or snake_case part starts at `i`.
pub fn part_starts(b: &[u8], i: usize) -> bool {
    let c = b[i];
    if !c.is_ascii_alphanumeric() && c < 0x80 {
        return false;
    }
    if i == 0 {
        return true;
    }
    let p = b[i - 1];
    if !p.is_ascii_alphanumeric() && p < 0x80 {
        return true;
    }
    if p >= 0x80 && after_separator(b, i) {
        return true;
    }
    c.is_ascii_uppercase() && (!p.is_ascii_uppercase() || b.get(i + 1).is_some_and(u8::is_ascii_lowercase))
}

/// End of the part that starts at `i`.
pub fn part_end(b: &[u8], i: usize) -> usize {
    let mut j = i + 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] >= 0x80 && separator(b, j) == 0) && !part_starts(b, j) {
        j += 1;
    }
    j
}

/// Call `f(term, compound)` for every term in `b`. `buf` is scratch space reused between calls.
pub fn each_term(b: &[u8], buf: &mut String, mut f: impl FnMut(&str, bool)) {
    let mut i = 0;
    while i < b.len() {
        if word_ends(b, i) {
            i += separator(b, i).max(1);
            continue;
        }
        let start = i;
        while !word_ends(b, i) {
            i += 1;
        }
        let word = &b[start..i];
        let mut parts = 0;
        let mut j = 0;
        while j < word.len() {
            if !part_starts(word, j) {
                j += 1;
                continue;
            }
            let end = part_end(word, j);
            parts += 1;
            if (2..=MAX_WORD).contains(&(end - j)) && !word[j].is_ascii_digit() {
                lower(&word[j..end], buf);
                f(stem(buf), false);
            }
            j = end;
        }
        if parts > 1 && word.len() <= MAX_WORD {
            lower(word, buf);
            f(buf, true);
        }
    }
}

fn lower(b: &[u8], buf: &mut String) {
    buf.clear();
    buf.push_str(&String::from_utf8_lossy(b));
    buf.make_ascii_lowercase();
}

pub fn query_terms(query: &str) -> Vec<Term> {
    let mut out: Vec<Term> = Vec::new();
    each_term(query.as_bytes(), &mut String::new(), |t, compound| {
        let term = Term { text: t.to_string(), compound };
        // Stop words are compared stemmed, because `t` already is.
        if (compound || !STOP.iter().any(|s| stem(s) == t)) && !out.contains(&term) {
            out.push(term);
        }
    });
    out.truncate(MAX_TERMS);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(s: &str) -> Vec<String> {
        let mut v = Vec::new();
        each_term(s.as_bytes(), &mut String::new(), |t, _| v.push(t.to_string()));
        v
    }

    #[test]
    fn splits_identifiers() {
        assert_eq!(
            all("HTTPServer use_adpf_hint"),
            ["http", "serv", "httpserver", "use", "adpf", "hint", "use_adpf_hint"]
        );
        assert_eq!(all("sha256 żółw"), ["sha256", "żółw"]);
    }

    #[test]
    fn punctuation_outside_ascii_separates_words() {
        assert_eq!(
            all("\u{feff}earlybird “każdy” départ… naïve—lateBird"),
            ["earlybird", "każdy", "départ", "naïve", "late", "bird", "latebird"]
        );
        assert_eq!(all("«żółw»\u{a0}µs 設定。値"), ["żółw", "µs", "設定", "値"]);
        // Joiners belong to the word, and a cut sequence is not punctuation.
        assert_eq!(all("می\u{200c}خواهم"), ["می\u{200c}خواهم"]);
        assert_eq!(separator(b"\xe2\x80", 0), 0);
    }

    #[test]
    fn stems_agree() {
        for w in ["resolve", "resolver", "resolves", "resolving", "resolved"] {
            assert_eq!(stem(w), "resolv", "{w}");
        }
        assert_eq!(stem("class"), "class");
        assert_eq!(stem("status"), "status");
    }

    #[test]
    fn query_drops_stop_words_and_repeats() {
        let t: Vec<_> =
            query_terms("where is the stream resolved in StreamResolver").into_iter().map(|t| t.text).collect();
        assert_eq!(t, ["stream", "resolv", "streamresolver"]);
    }
}

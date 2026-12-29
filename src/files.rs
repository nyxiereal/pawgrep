//! Which files count as searchable text, and how to walk them.
use crate::mask::{Family, family};
use ignore::{DirEntry, WalkBuilder, WalkState};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Large data files say little about a project, but some projects keep a whole subsystem in one large source file.
const MAX_DATA: u64 = 1 << 20;
const MAX_SOURCE: u64 = 16 << 20;
/// Buffers above this size go back to the allocator, because the daemon has little memory.
const KEEP_BUFFER: usize = 2 << 20;

fn is_prose(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [".md", ".mdx", ".rst"].iter().any(|e| name.ends_with(e))
}

fn max_len(name: &str) -> u64 {
    if family(name) == Family::Text && !is_prose(name) { MAX_DATA } else { MAX_SOURCE }
}

const SKIP_DIRS: &[&str] = &["node_modules", "__pycache__"];
const SKIP_FILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "go.sum",
    "poetry.lock",
    "uv.lock",
    "composer.lock",
    "Gemfile.lock",
    "flake.lock",
];

fn skip_ext(ext: &[u8]) -> bool {
    let mut lower = [0; b"safetensors".len()];
    let Some(lower) = lower.get_mut(..ext.len()) else { return false };
    lower.copy_from_slice(ext);
    lower.make_ascii_lowercase();
    matches!(
        &*lower,
        b"png"
            | b"jpg"
            | b"jpeg"
            | b"gif"
            | b"webp"
            | b"avif"
            | b"ico"
            | b"bmp"
            | b"svg"
            | b"pdf"
            | b"mp3"
            | b"mp4"
            | b"mkv"
            | b"ogg"
            | b"opus"
            | b"wav"
            | b"flac"
            | b"webm"
            | b"zip"
            | b"gz"
            | b"xz"
            | b"zst"
            | b"bz2"
            | b"7z"
            | b"tar"
            | b"jar"
            | b"apk"
            | b"aar"
            | b"apex"
            | b"dex"
            | b"class"
            | b"o"
            | b"a"
            | b"so"
            | b"dll"
            | b"exe"
            | b"dylib"
            | b"rlib"
            | b"rmeta"
            | b"bin"
            | b"img"
            | b"dat"
            | b"db"
            | b"sqlite"
            | b"woff"
            | b"woff2"
            | b"ttf"
            | b"otf"
            | b"eot"
            | b"pyc"
            | b"wasm"
            | b"map"
            | b"pb"
            | b"onnx"
            | b"safetensors"
    )
}

pub fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8)
}

/// Hidden names worth searching. Others often hold credentials, such as `.env`.
const HIDDEN_OK: &[&str] = &[".github", ".gitlab", ".gitlab-ci.yml", ".circleci", ".forgejo", ".gitea", ".buildkite"];

fn wanted(e: &DirEntry, mounts: &[PathBuf]) -> bool {
    if e.depth() == 0 {
        return true;
    }
    let name = e.file_name().as_encoded_bytes();
    if name.starts_with(b".") && !HIDDEN_OK.iter().any(|ok| name == ok.as_bytes()) {
        return false;
    }
    if e.file_type().is_some_and(|t| t.is_dir()) {
        // AOSP has no top-level .gitignore to exclude its build output.
        let aosp_out = name == b"out" && e.path().parent().is_some_and(|p| p.join(".repo").exists());
        return !(aosp_out || SKIP_DIRS.iter().any(|d| name == d.as_bytes()) || mounts.iter().any(|m| m == e.path()));
    }
    if SKIP_FILES.iter().any(|f| name == f.as_bytes()) {
        return false;
    }
    memchr::memrchr(b'.', name).is_none_or(|i| !skip_ext(&name[i + 1..]))
}

pub fn incomplete_walk(e: &std::io::Error) -> bool {
    !matches!(e.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound)
}

/// Visit files on several threads. Each thread owns a `T`, and all of them are returned.
/// The flag marks a timeout, or without a deadline, an I/O error that could hide files.
pub fn walk<T: Send>(
    root: &Path,
    threads: usize,
    deadline: Option<Instant>,
    new: impl Fn() -> T + Sync,
    visit: impl Fn(&mut T, &Path) + Sync,
) -> (Vec<T>, bool) {
    struct Local<'a, T> {
        value: Option<T>,
        done: &'a Mutex<Vec<T>>,
    }
    impl<T> Drop for Local<'_, T> {
        fn drop(&mut self) {
            if let (Some(v), Ok(mut d)) = (self.value.take(), self.done.lock()) {
                d.push(v);
            }
        }
    }
    let done = Mutex::new(Vec::new());
    let late = AtomicBool::new(false);
    let incomplete = AtomicBool::new(false);
    // Another disk mounted inside a project is not part of it.
    let mounts = mounts_below(root);
    WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        // Git ignores the rules of an outer repository inside a nested one.
        .parents(!root.join(".git").exists())
        .threads(threads)
        .filter_entry(move |e| wanted(e, &mounts))
        .build_parallel()
        .run(|| {
            let mut local = Local { value: Some(new()), done: &done };
            let (late, visit, incomplete) = (&late, &visit, &incomplete);
            Box::new(move |entry| {
                if late.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() > d) {
                    late.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
                if deadline.is_none() {
                    let err = match &entry {
                        Ok(e) => e.error(),
                        Err(e) => Some(e),
                    };
                    if err.and_then(ignore::Error::io_error).is_some_and(incomplete_walk) {
                        incomplete.store(true, Ordering::Relaxed);
                    }
                }
                if let Ok(e) = entry
                    && e.file_type().is_some_and(|t| t.is_file())
                    && let Some(v) = local.value.as_mut()
                {
                    visit(v, e.path());
                }
                WalkState::Continue
            })
        });
    (done.into_inner().unwrap_or_default(), late.into_inner() || incomplete.into_inner())
}

/// Read a text file into `buf`. False for binaries, minified bundles, large and unreadable files.
pub fn read_text(path: &Path, buf: &mut Vec<u8>) -> bool {
    if buf.capacity() > KEEP_BUFFER {
        *buf = Vec::new();
    }
    // The file may have been swapped for a FIFO since the walk, and opening one would block forever.
    let open = || {
        use std::os::unix::fs::OpenOptionsExt;
        File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path)
    };
    let Ok(f) = open() else { return false };
    let Ok(meta) = f.metadata() else { return false };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_SOURCE {
        return false;
    }
    read_contents(f, path, meta.len() as usize, buf)
}

fn read_contents(mut f: impl Read, path: &Path, len: usize, buf: &mut Vec<u8>) -> bool {
    let name = || path.file_name().unwrap_or_default().to_string_lossy();
    if len > MAX_DATA as usize && len > max_len(&name()) as usize {
        return false;
    }
    // Ask for one extra byte to catch appends. Probe large files for NULs before allocating the rest.
    let first = if len >= 128 << 10 { 8192 } else { len + 1 };
    buf.resize(first, 0);
    let n = match f.read(buf) {
        Ok(n) => n,
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => 0,
        Err(_) => return false,
    };
    buf.truncate(n);
    if memchr::memchr(0, buf).is_some() {
        return false;
    }
    if n != len {
        let max = max_len(&name()) as usize;
        buf.reserve(len + 1 - n);
        if f.take((max + 1 - n) as u64).read_to_end(buf).is_err()
            || buf.len() > max
            || memchr::memchr(0, &buf[n..]).is_some()
        {
            return false;
        }
    }
    // Long lines mean minified code, except in prose, where a table row or paragraph is one line.
    buf.len() < 20_000 || is_prose(&name()) || buf.len() / (memchr::memchr_iter(b'\n', buf).count() + 1) < 400
}

/// Resolve the directory to search, refusing ones that would crawl a whole disk.
pub fn resolve_root(root: Option<&str>, cwd: &Path) -> Result<PathBuf, String> {
    let given = root.filter(|r| !r.is_empty()).map_or_else(|| cwd.to_path_buf(), |r| cwd.join(r));
    let path = given.canonicalize().map_err(|e| format!("{}: {e}", given.display()))?;
    if !path.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    let home = std::env::var_os("HOME").and_then(|h| Path::new(&h).canonicalize().ok());
    if path.parent().is_none() || home.is_some_and(|h| h.starts_with(&path)) || holds_mount(&path) {
        return Err(format!("{} is too broad. Pass a project directory as root.", path.display()));
    }
    Ok(path)
}

/// True for a mount point, and for a directory such as `/mnt` that has mounts below it.
fn holds_mount(path: &Path) -> bool {
    // A project bind-mounted into a container is a mount point too, so a repository is always allowed.
    if path.join(".git").exists() || path.join(".repo").exists() {
        return false;
    }
    !mounts_below(path).is_empty()
}

/// Mount points at or below `path`.
fn mounts_below(path: &Path) -> Vec<PathBuf> {
    let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let points = table.lines().filter_map(|l| l.split(' ').nth(4)).map(|m| PathBuf::from(m.replace("\\040", " ")));
    points.filter(|m| m.starts_with(path)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_binary_extensions_in_any_ascii_case() {
        assert!(skip_ext(b"JpG"));
        assert!(skip_ext(b"SAFETENSORS"));
        assert!(!skip_ext(b"safetensors2"));
        assert!(!skip_ext(b"rs"));
    }

    #[test]
    fn short_reads_and_appends_keep_all_bytes_and_enforce_the_limit() {
        let path = Path::new("x.xml");
        let mut buf = vec![0; 20];
        assert!(read_contents(b"ab".as_slice().chain(&b"cdef"[..]), path, 6, &mut buf));
        assert_eq!(buf, b"abcdef");
        assert!(read_contents(&b"abcdef"[..], path, 2, &mut buf));
        assert_eq!(buf, b"abcdef");
        assert!(read_contents(&b"abc"[..], path, 6, &mut buf));
        assert_eq!(buf, b"abc");
        assert!(!read_contents(std::io::repeat(b'\n'), path, 2, &mut buf));
        assert_eq!(buf.len(), MAX_DATA as usize + 1);
    }

    #[test]
    fn checks_both_sides_of_the_binary_probe() {
        let path = Path::new("x.rs");
        let mut buf = Vec::new();
        let mut file = vec![b'\n'; 128 << 10];
        file[0] = 0;
        assert!(!read_contents(&file[..], path, file.len(), &mut buf));
        assert!(buf.capacity() < file.len());
        file[0] = b'\n';
        file[8192] = 0;
        assert!(!read_contents(&file[..], path, file.len(), &mut buf));
        file[8192] = b'\n';
        assert!(read_contents(&file[..], path, file.len(), &mut buf));
        assert_eq!(buf, file);
    }
}

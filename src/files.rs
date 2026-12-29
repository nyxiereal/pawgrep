//! Which files count as searchable text, and how to walk them.
use ignore::{DirEntry, WalkBuilder, WalkState};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub const MAX_FILE: u64 = 1 << 20;

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".repo",
    ".hg",
    ".svn",
    ".jj",
    ".zvec-grep",
    ".gradle",
    ".idea",
    ".kotlin",
    ".venv",
    ".cache",
    ".next",
    "node_modules",
    "__pycache__",
];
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
const SKIP_EXTS: &[&str] = &[
    "png",
    "jpg",
    "jpeg",
    "gif",
    "webp",
    "avif",
    "ico",
    "bmp",
    "svg",
    "pdf",
    "mp3",
    "mp4",
    "mkv",
    "ogg",
    "opus",
    "wav",
    "flac",
    "webm",
    "zip",
    "gz",
    "xz",
    "zst",
    "bz2",
    "7z",
    "tar",
    "jar",
    "apk",
    "aar",
    "apex",
    "dex",
    "class",
    "o",
    "a",
    "so",
    "dll",
    "exe",
    "dylib",
    "rlib",
    "rmeta",
    "bin",
    "img",
    "dat",
    "db",
    "sqlite",
    "woff",
    "woff2",
    "ttf",
    "otf",
    "eot",
    "pyc",
    "wasm",
    "map",
    "pb",
    "onnx",
    "safetensors",
];

pub fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8)
}

fn wanted(e: &DirEntry) -> bool {
    let name = e.file_name().to_string_lossy();
    if e.file_type().is_some_and(|t| t.is_dir()) {
        // AOSP has no top-level .gitignore to exclude its build output.
        let aosp_out = name == "out" && e.path().parent().is_some_and(|p| p.join(".repo").exists());
        return e.depth() == 0 || !(aosp_out || SKIP_DIRS.contains(&&*name));
    }
    if SKIP_FILES.contains(&&*name) {
        return false;
    }
    match name.rsplit_once('.') {
        Some((_, ext)) => !SKIP_EXTS.contains(&&*ext.to_ascii_lowercase()),
        None => true,
    }
}

/// Visit files on several threads. Each thread owns a `T`, and all of them are returned.
/// The flag is true when the deadline cut the walk short.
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
    WalkBuilder::new(root).hidden(false).require_git(false).threads(threads).filter_entry(wanted).build_parallel().run(
        || {
            let mut local = Local { value: Some(new()), done: &done };
            let (late, visit) = (&late, &visit);
            Box::new(move |entry| {
                if late.load(Ordering::Relaxed) || deadline.is_some_and(|d| Instant::now() > d) {
                    late.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
                if let Ok(e) = entry
                    && e.file_type().is_some_and(|t| t.is_file())
                    && let Some(v) = local.value.as_mut()
                {
                    visit(v, e.path());
                }
                WalkState::Continue
            })
        },
    );
    (done.into_inner().unwrap_or_default(), late.into_inner())
}

/// Read a text file into `buf`. False for binaries, minified bundles, large and unreadable files.
pub fn read_text(path: &Path, buf: &mut Vec<u8>) -> bool {
    buf.clear();
    // The file may have been swapped for a FIFO since the walk, and opening one would block forever.
    let open = || {
        use std::os::unix::fs::OpenOptionsExt;
        File::options().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path)
    };
    let Ok(mut f) = open() else { return false };
    let Ok(meta) = f.metadata() else { return false };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_FILE {
        return false;
    }
    buf.reserve(meta.len() as usize + 1);
    let mut head = [0u8; 4096];
    let Ok(n) = f.read(&mut head) else { return false };
    if head[..n].contains(&0) {
        return false;
    }
    buf.extend_from_slice(&head[..n]);
    if f.take(MAX_FILE).read_to_end(buf).is_err() || buf.contains(&0) {
        return false;
    }
    let lines = buf.iter().filter(|&&b| b == b'\n').count() + 1;
    buf.len() < 20_000 || buf.len() / lines < 400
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
    let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    table.lines().filter_map(|l| l.split(' ').nth(4)).any(|m| Path::new(&m.replace("\\040", " ")).starts_with(path))
}

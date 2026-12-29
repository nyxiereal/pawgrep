//! The shared process that runs searches. One JSON request and one JSON reply per connection.
use crate::{defs, files, search};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

const TIME_LIMIT: Duration = Duration::from_secs(10);
const IDLE_EXIT: Duration = Duration::from_secs(300);
pub(crate) const MAX_REQUEST: usize = 64 << 10;
pub(crate) const TOO_LARGE: &str = "request exceeds 64 KiB";
/// Searches running at once. Others wait, so parallel agents cannot multiply CPU and memory use.
const SLOTS: usize = 2;

/// The file this daemon runs from, and what identified it at startup.
static INSTALLED: OnceLock<Option<(PathBuf, Identity)>> = OnceLock::new();

/// Inode and modification time.
type Identity = (u64, i64, i64);

fn identity(path: &Path) -> Option<Identity> {
    path.metadata().ok().map(|m| (m.ino(), m.mtime(), m.mtime_nsec()))
}

/// True when an upgrade has replaced the file this daemon runs from. After a restart the two match again, so this can
/// never restart the daemon twice for one upgrade. A missing file is an upgrade in progress or a removal.
fn replaced() -> bool {
    let installed = INSTALLED.get_or_init(|| {
        let path = std::env::current_exe().ok()?;
        let id = identity(&path)?;
        Some((path, id))
    });
    installed.as_ref().is_some_and(|(path, id)| identity(path).is_some_and(|now| now != *id))
}

pub fn socket_path() -> PathBuf {
    if let Some(p) = std::env::var_os("PAWGREP_SOCKET") {
        return p.into();
    }
    // SAFETY: getuid has no preconditions.
    let fallback = || PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
    std::env::var_os("XDG_RUNTIME_DIR").map_or_else(fallback, PathBuf::from).join("pawgrep.sock")
}

/// Run one tool call in this process.
pub fn run(tool: &str, args: &Value, cwd: &Path) -> Result<String, String> {
    run_in_slot(Slot::take(), tool, args, cwd)
}

fn run_in_slot(_slot: Slot, tool: &str, args: &Value, cwd: &Path) -> Result<String, String> {
    let text = |k: &str| args.get(k).and_then(Value::as_str);
    let need = |k: &str| text(k).filter(|s| !s.trim().is_empty()).ok_or(format!("{k} is required"));
    let deadline = Instant::now() + TIME_LIMIT;
    match tool {
        "search" => {
            let query = need("query")?;
            let root = files::resolve_root(text("root"), cwd)?;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(search::DEFAULT_LIMIT as u64);
            search::search(&root, query, limit.min(search::MAX_LIMIT as u64) as usize, deadline)
                .map(|f| search::render(&f))
        }
        "definition" => {
            let symbol = need("symbol")?;
            defs::definition(&files::resolve_root(text("root"), cwd)?, symbol, deadline)
        }
        _ => Err(format!("unknown tool {tool}")),
    }
}

#[derive(Default)]
struct State {
    open: usize,
    retiring: bool,
    last: Option<Instant>,
}

#[derive(Default)]
struct Shared {
    /// systemd holds the socket and starts a new daemon after this one exits.
    activated: bool,
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Gives the connection back even when a search panics.
struct Open(Arc<Shared>);
impl Drop for Open {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        s.open -= 1;
        s.last = Some(Instant::now());
        if s.retiring && s.open == 0 {
            std::process::exit(0);
        }
    }
}

/// Searches running in this process. The daemon and a relay without a daemon share this limit.
static RUNNING: Mutex<usize> = Mutex::new(0);
static FREED: Condvar = Condvar::new();

struct Slot;
impl Slot {
    fn take() -> Self {
        let mut n = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        while *n >= SLOTS {
            n = FREED.wait(n).unwrap_or_else(PoisonError::into_inner);
        }
        *n += 1;
        Self
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        FREED.notify_one();
    }
}

/// Read one extra byte so a valid JSON prefix cannot stand in for a longer request.
pub(crate) fn read_request(input: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<usize> {
    line.clear();
    let n = input.take(MAX_REQUEST as u64 + 1).read_until(b'\n', line)?;
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    Ok(n)
}

fn disconnected(stream: &UnixStream) -> bool {
    // EOF alone can mean the client finished writing and still expects a reply.
    let mut fd = libc::pollfd { fd: stream.as_raw_fd(), events: 0, revents: 0 };
    // SAFETY: fd is one writable pollfd and the stream is borrowed for this call.
    unsafe { libc::poll(&mut fd, 1, 0) > 0 && fd.revents & libc::POLLHUP != 0 }
}

fn answer(shared: &Shared, mut stream: &UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut line = Vec::new();
    read_request(&mut BufReader::new(stream), &mut line)?;
    if line.len() > MAX_REQUEST {
        return writeln!(stream, "{}", json!({"error": TOO_LARGE}));
    }
    let result = match serde_json::from_slice::<Value>(&line) {
        // The request goes back unanswered and the caller retries against the new binary.
        Ok(_) if shared.activated && (shared.lock().retiring || replaced()) => {
            shared.lock().retiring = true;
            return stream.write_all(b"{\"stale\":true}\n");
        }
        Ok(req) => {
            let slot = Slot::take();
            if disconnected(stream) {
                return Ok(());
            }
            let cwd = PathBuf::from(req["cwd"].as_str().unwrap_or("/"));
            let tool = req["tool"].as_str().unwrap_or("");
            std::panic::catch_unwind(|| run_in_slot(slot, tool, &req["args"], &cwd))
                .unwrap_or_else(|_| Err("internal error, see the pawgrep journal".into()))
        }
        Err(e) => Err(format!("bad request: {e}")),
    };
    let reply = match result {
        Ok(t) => json!({"ok": t}),
        Err(e) => json!({"error": e}),
    };
    stream.write_all(format!("{reply}\n").as_bytes())
}

/// The listener systemd passed in, or a new one.
fn listener() -> io::Result<(UnixListener, bool)> {
    let var = |k| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok());
    if var("LISTEN_PID") == Some(std::process::id()) && var("LISTEN_FDS").is_some_and(|n| n >= 1) {
        // SAFETY: systemd passes the first socket as descriptor 3 and nothing else here uses it.
        return Ok((unsafe { UnixListener::from_raw_fd(3) }, true));
    }
    let path = socket_path();
    // Held until exit, so two daemons starting together cannot replace each other's socket.
    // SAFETY: umask has no preconditions.
    unsafe { libc::umask(0o077) };
    let lock = std::fs::File::create(path.with_extension("lock"))?;
    // SAFETY: flock on a descriptor this function owns.
    let locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 };
    std::mem::forget(lock);
    if !locked || UnixStream::connect(&path).is_ok() {
        return Err(io::Error::other(format!("a daemon already listens on {}", path.display())));
    }
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    let l = UnixListener::bind(&path)?;
    Ok((l, false))
}

pub fn serve() -> io::Result<()> {
    replaced();
    let (listener, activated) = listener()?;
    let shared = Arc::new(Shared { activated, ..Shared::default() });
    shared.lock().last = Some(Instant::now());
    if activated {
        let shared = shared.clone();
        // systemd keeps the socket, so the next request starts a new daemon.
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(30));
                let s = shared.lock();
                if s.open == 0 && s.last.is_some_and(|t| t.elapsed() > IDLE_EXIT) {
                    std::process::exit(0);
                }
            }
        });
    }
    loop {
        let stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) => {
                eprintln!("accept: {e}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        shared.lock().open += 1;
        let open = Open(shared.clone());
        std::thread::spawn(move || {
            if let Err(e) = answer(&open.0, &stream) {
                eprintln!("request: {e}");
            }
        });
    }
}

/// Ask the daemon, or do the work here when no daemon answers. A search changes nothing, so repeating it is safe.
pub fn call(tool: &str, args: &Value, cwd: &Path) -> Result<String, String> {
    let Some(dir) = cwd.to_str() else { return run(tool, args, cwd) };
    let req = json!({"tool": tool, "args": args, "cwd": dir});
    let line = format!("{req}\n");
    if line.len() > MAX_REQUEST + 1 {
        return Err(TOO_LARGE.into());
    }
    let ask = || -> io::Result<Value> {
        let stream = UnixStream::connect(socket_path())?;
        stream.set_read_timeout(Some(Duration::from_secs(90)))?;
        (&stream).write_all(line.as_bytes())?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line)?;
        Ok(serde_json::from_str(&line)?)
    };
    // An outdated daemon finishes its searches and exits, and then systemd starts the new one.
    let patience = Instant::now() + 6 * TIME_LIMIT;
    while let Ok(reply) = ask() {
        if reply["stale"] != true {
            return match reply["ok"].as_str() {
                Some(t) => Ok(t.to_string()),
                None => Err(reply["error"].as_str().unwrap_or("bad reply from the pawgrep daemon").to_string()),
            };
        }

        // Searching here instead would run outside the daemon's limits.
        if Instant::now() > patience {
            return Err("the pawgrep daemon is busy restarting after an upgrade, try again".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    run(tool, args, cwd)
}

#[test]
fn a_client_can_finish_writing_and_still_wait_for_results() {
    let (client, server) = UnixStream::pair().unwrap();
    client.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(!disconnected(&server));
    drop(client);
    assert!(disconnected(&server));
}

#[test]
fn request_limit_excludes_newline_and_rejects_valid_prefixes() {
    let mut line = Vec::new();
    let prefix = format!("{{}}{}", " ".repeat(MAX_REQUEST - 2));
    let input = format!("{prefix}\n{prefix}extra\nnext\n");
    let mut reader = input.as_bytes();
    read_request(&mut reader, &mut line).unwrap();
    assert_eq!(line.len(), MAX_REQUEST);
    read_request(&mut reader, &mut line).unwrap();
    assert!(line.len() > MAX_REQUEST);
    reader.skip_until(b'\n').unwrap();
    read_request(&mut reader, &mut line).unwrap();
    assert_eq!(line, b"next");
}

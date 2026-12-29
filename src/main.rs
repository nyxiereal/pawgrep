use pawgrep::{daemon, files, index, mcp};
use serde_json::json;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

const HELP: &str = "pawgrep: ranked code search for coding agents

  pawgrep [-n LIMIT] [-C DIR] WORDS...   find where something is implemented
  pawgrep def [-C DIR] SYMBOL            print the source of a symbol
  pawgrep index [--full] [DIR]           build or refresh the index for a huge tree
  pawgrep index --drop [DIR]             delete that index
  pawgrep setup                          install the systemd user service
  pawgrep mcp                            MCP server on stdio, for agents
  pawgrep daemon                         run the shared daemon in the foreground

Trees under about 20,000 files need no index.";

const SERVICE: &str = include_str!("../systemd/pawgrep.service");
const SOCKET: &str = include_str!("../systemd/pawgrep.socket");

fn setup() -> Result<(), String> {
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    let config =
        std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| PathBuf::from(&home).join(".config"), PathBuf::from);
    let dir = config.join("systemd/user");
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe
        .to_str()
        .filter(|e| !e.contains(['"', '\\', '%', '$', '\n']))
        .ok_or("the path of this binary cannot be used in a unit file")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    for (name, text) in [("pawgrep.service", SERVICE.replace("@EXE@", exe)), ("pawgrep.socket", SOCKET.to_string())] {
        std::fs::write(dir.join(name), text).map_err(|e| format!("{name}: {e}"))?;
    }
    // Version 0.1.0 could leave the units disabled by systemd's start limit. This fails when they are not loaded yet.
    let _ = Command::new("systemctl")
        .args(["--user", "reset-failed", "pawgrep.service", "pawgrep.socket"])
        .stderr(Stdio::null())
        .status();
    for args in [&["daemon-reload"][..], &["enable", "--now", "pawgrep.socket"], &["try-restart", "pawgrep.service"]] {
        let ok = Command::new("systemctl").arg("--user").args(args).status().map_err(|e| format!("systemctl: {e}"))?;
        if !ok.success() {
            return Err(format!("systemctl --user {} failed", args.join(" ")));
        }
    }
    println!("pawgrep.socket is listening. Add this MCP server to each agent:\n  command: {exe}\n  args: [\"mcp\"]");
    Ok(())
}

fn index_command(args: &[String]) -> Result<(), String> {
    let (mut full, mut drop, mut dir) = (false, false, None);
    for a in args {
        match a.as_str() {
            "--full" => full = true,
            "--drop" => drop = true,
            f if f.starts_with('-') => return Err(format!("unknown option {f}")),
            _ if dir.is_some() => return Err("index takes one directory".into()),
            d => dir = Some(d),
        }
    }
    let root = files::resolve_root(dir, &std::env::current_dir().map_err(|e| e.to_string())?)?;
    if drop {
        let had = index::drop_index(&root).map_err(|e| e.to_string())?;
        println!("{}", if had { "index deleted" } else { "no index for this directory" });
        return Ok(());
    }
    // File names and words from private code should not be readable by other users.
    // SAFETY: umask has no preconditions.
    unsafe { libc::umask(0o077) };
    // By default glibc keeps freed buffers once a large one was used, which doubles the memory of a build.
    #[cfg(target_env = "gnu")]
    // SAFETY: mallopt only sets a tuning value, and no other thread runs yet.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 << 10);
    }
    let (r, secs) = index::timed(&root, full).map_err(|e| e.to_string())?;
    let mb = |b: u64| b as f64 / 1e6;
    let kind = if r.full { "built" } else { "refreshed" };
    println!(
        "{kind} in {secs:.1}s: {} files, {} indexed, {} replaced or removed, {:.1} MB written, {:.1} MB on disk",
        r.files,
        r.changed,
        r.removed,
        mb(r.written),
        mb(r.size)
    );
    Ok(())
}

fn query(tool: &str, key: &str, args: &[String]) -> Result<(), String> {
    let (mut limit, mut root, mut words) = (None, None, Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-n" => limit = Some(it.next().and_then(|n| n.parse::<u64>().ok()).ok_or("-n needs a number")?),
            "-C" => root = Some(it.next().ok_or("-C needs a directory")?),
            "--" => words.extend(it.by_ref().cloned()),
            f if f.starts_with('-') => return Err(format!("unknown option {f}, see pawgrep --help")),
            w => words.push(w.to_string()),
        }
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    println!("{}", daemon::call(tool, &json!({key: words.join(" "), "limit": limit, "root": root}), &cwd)?);
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !matches!(args.first().map(String::as_str), Some("mcp" | "daemon")) {
        // Writing to a closed pipe should end a command quietly. A server must survive it.
        // SAFETY: called before any thread starts.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    let result = match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => {
            println!("{HELP}");
            Ok(())
        }
        Some("-V" | "--version") => {
            println!("pawgrep {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("mcp") => mcp::serve().map_err(|e| e.to_string()),
        Some("daemon") => daemon::serve().map_err(|e| e.to_string()),
        Some("setup") => setup(),
        Some("index") => index_command(&args[1..]),
        Some("def") => query("definition", "symbol", &args[1..]),
        Some(_) => query("search", "query", &args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pawgrep: {e}");
            ExitCode::FAILURE
        }
    }
}

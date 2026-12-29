//! Runs the real binary, because the socket, the index files and the MCP relay only matter end to end.
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let e = Self { dir: tempfile::tempdir().unwrap() };
        e.write("src/player.rs", "use std::io;\n\npub struct Player;\n\nimpl Player {\n    pub fn resume_playback(&self) -> u32 {\n        restore_queue_position()\n    }\n}\n");
        e.write("src/net.rs", "pub fn open_socket() {\n    // connects to the server\n}\n");
        e.write("ignored/copy.rs", "pub fn resume_playback() {}\n");
        e.write(".gitignore", "ignored/\n");
        e
    }
    fn root(&self) -> PathBuf {
        self.dir.path().join("tree")
    }
    fn write(&self, rel: &str, text: &str) {
        let p = self.root().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_pawgrep"));
        c.args(args)
            .current_dir(self.root())
            .env("PAWGREP_DATA", self.dir.path().join("data"))
            .env("PAWGREP_SOCKET", self.dir.path().join("sock"));
        c
    }
    fn run(&self, args: &[&str]) -> (bool, String) {
        let o = self.cmd(args).output().unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr))
    }
    fn ok(&self, args: &[&str]) -> String {
        let (ok, out) = self.run(args);
        assert!(ok, "{args:?}: {out}");
        out
    }
    /// Enough files that the index is used instead of a live scan.
    fn fill(&self) {
        for i in 0..20_100 {
            let d = self.root().join(format!("gen/{}", i / 500));
            if i % 500 == 0 {
                fs::create_dir_all(&d).unwrap();
            }
            fs::write(d.join(format!("f{i}.txt")), format!("filler number{i} playback\n")).unwrap();
        }
    }
    fn daemon(&self) -> Daemon {
        let child = self.cmd(&["daemon"]).stderr(Stdio::null()).spawn().unwrap();
        let t = Instant::now();
        while std::os::unix::net::UnixStream::connect(self.dir.path().join("sock")).is_err() {
            assert!(t.elapsed() < Duration::from_secs(5), "daemon did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        Daemon(child)
    }
}

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn index_files(p: &Path) -> Vec<PathBuf> {
    fs::read_dir(p).unwrap().flat_map(|d| fs::read_dir(d.unwrap().path()).unwrap()).map(|f| f.unwrap().path()).collect()
}

#[test]
fn live_search_sees_edits_at_once() {
    let e = Env::new();
    let out = e.ok(&["resuming", "playback"]);
    assert!(out.starts_with("src/player.rs:6-8 pub fn resume_playback(&self) -> u32"), "{out}");
    assert!(!out.contains("ignored/"), "{out}");
    e.write("src/new.rs", "fn brand_new_feature() {}\n");
    assert!(e.ok(&["brand", "new", "feature"]).starts_with("src/new.rs:1-1"));
    assert_eq!(e.ok(&["zzzunknownzzz"]).trim(), "no matches");
    assert!(!e.dir.path().join("data").exists(), "a live search must not write");
}

#[test]
fn definition_prints_the_body() {
    let e = Env::new();
    let out = e.ok(&["def", "Player.resume_playback"]);
    assert_eq!(
        out,
        "src/player.rs:6-8\n    pub fn resume_playback(&self) -> u32 {\n        restore_queue_position()\n    }\n"
    );
    assert!(e.ok(&["def", "missing_symbol"]).contains("no definition"));
    assert!(!e.run(&["def", "two words"]).0);
}

#[test]
fn refuses_broad_and_missing_roots() {
    let e = Env::new();
    let (ok, out) = e.run(&["-C", "/", "x1"]);
    assert!(!ok && out.contains("too broad"), "{out}");
    assert!(!e.run(&["-C", "/nonexistent-dir", "query"]).0);
    assert!(!e.run(&["index", "/"]).0);
    // Not mount points themselves on most systems, but they hold mounts.
    for dir in ["/dev", "/sys", "/run"] {
        assert!(!e.run(&["-C", dir, "query"]).0, "{dir}");
    }
}

#[test]
fn index_follows_edits_and_survives_damage() {
    let e = Env::new();
    e.fill();
    assert!(e.ok(&["index"]).starts_with("built"));
    assert!(e.ok(&["resume", "playback"]).contains("src/player.rs:6-8"));
    assert!(e.ok(&["def", "open_socket"]).starts_with("src/net.rs:1-3"));

    e.write("src/net.rs", "pub fn renamed_connector() {}\n");
    e.write("src/added.rs", "pub fn added_later() {}\n");
    fs::remove_file(e.root().join("src/player.rs")).unwrap();
    let out = e.ok(&["index"]);
    assert!(out.starts_with("refreshed") && out.contains(" 2 indexed, 2 replaced or removed"), "{out}");
    assert!(e.ok(&["def", "renamed_connector"]).starts_with("src/net.rs:1-1"));
    assert!(e.ok(&["added", "later"]).starts_with("src/added.rs:1-1"));
    assert!(e.ok(&["def", "open_socket"]).contains("no definition"));
    assert!(e.ok(&["resume", "playback"]).lines().all(|l| !l.starts_with("src/player.rs")));

    // A search below an indexed root only returns files below it, relative to it.
    assert!(e.ok(&["-C", "src", "added", "later"]).starts_with("added.rs:1-1"));

    let files = index_files(&e.dir.path().join("data"));
    assert!(files.iter().all(|f| f.extension().is_none_or(|x| x != "tmp")), "{files:?}");
    for f in files.iter().filter(|f| f.extension().is_some_and(|x| x == "idx")) {
        let b = fs::read(f).unwrap();
        fs::write(f, &b[..b.len() / 2]).unwrap();
    }
    assert!(e.ok(&["added", "later"]).starts_with("src/added.rs:1-1"), "a cut-off index must fall back to a live scan");
    assert!(e.ok(&["index"]).starts_with("built"));
    e.ok(&["index", "--drop"]);
    assert!(e.ok(&["index", "--drop"]).contains("no index"));
}

#[test]
fn mcp_relay_works_with_and_without_a_daemon() {
    let e = Env::new();
    for with_daemon in [false, true] {
        let _daemon = with_daemon.then(|| e.daemon());
        let mut p = e.cmd(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (mut stdin, mut out) = (p.stdin.take().unwrap(), BufReader::new(p.stdout.take().unwrap()));
        let mut ask = |m: Value| -> Value {
            writeln!(stdin, "{m}").unwrap();
            let mut l = String::new();
            out.read_line(&mut l).unwrap();
            serde_json::from_str(&l).unwrap()
        };
        let r = ask(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}));
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        let r = ask(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
        assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 2);
        assert!(r["result"].to_string().len() < 1200, "tool definitions are paid for in every session");
        let r = ask(
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search","arguments":{"query":"resume playback"}}}),
        );
        assert_eq!(r["result"]["isError"], false);
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().starts_with("src/player.rs:6-8"));
        let r = ask(json!({"jsonrpc":"2.0","id":"x","method":"tools/call","params":{"name":"search","arguments":{}}}));
        assert_eq!((&r["id"], &r["result"]["isError"]), (&json!("x"), &json!(true)));
        assert_eq!(ask(json!({"jsonrpc":"2.0","id":4,"method":"nope"}))["error"]["code"], -32601);
        drop(ask);
        drop(stdin);
        assert!(p.wait().unwrap().success());
    }
}

#[test]
fn daemon_survives_bad_clients() {
    let e = Env::new();
    let _d = e.daemon();
    let connect = || std::os::unix::net::UnixStream::connect(e.dir.path().join("sock")).unwrap();
    connect().write_all(b"not json\n").unwrap();
    connect().write_all(&vec![b'a'; 200_000]).ok();
    let root = e.root();
    writeln!(connect(), "{}", json!({"tool":"search","args":{"query":"playback"},"cwd":root})).unwrap();
    std::thread::scope(|s| {
        for _ in 0..12 {
            s.spawn(|| assert!(e.ok(&["resume", "playback"]).starts_with("src/player.rs")));
        }
    });
}

#[test]
fn refresh_keeps_the_best_file_first() {
    let e = Env::new();
    let plain = "pub fn main() { let x = 1; }\n";
    for i in 0..20_000 {
        e.write(&format!("gen/{}/f{i}.rs", i / 500), plain);
    }
    let long = "z".repeat(70);
    e.write("z.rs", &format!("{plain}// needle\nfn X() {{}}\nfn {long}() {{}}\n"));
    e.ok(&["index"]);
    let query = ["-n", "1", "pub", "fn", "main", "let", "needle"];
    assert!(e.ok(&query).starts_with("z.rs:"));
    for i in 0..1_600 {
        e.write(&format!("more/f{i}.rs"), plain);
    }
    assert!(e.ok(&["index"]).starts_with("refreshed"));
    assert!(e.ok(&query).starts_with("z.rs:"));
    assert!(e.ok(&[&long]).starts_with("z.rs:4-4"));
    assert!(e.run(&["def", "X"]).1.contains("narrower root"));
}

/// What an indexed search returns must match a live scan of the same tree, before and after a refresh.
#[test]
fn index_agrees_with_a_live_scan() {
    let e = Env::new();
    for i in 0..20_000 {
        e.write(&format!("scope/gen/{}/w{i}.txt", i / 500), "filler words here\n");
    }
    e.write(
        "scope/scope.rs",
        "fn unrelated() { long_enough_to_rank_below_the_filler_files_when_every_path_matches(); }\n",
    );
    e.write("scope/aa.rs", "// ocean\n");
    e.write("scope/bb.rs", "// tiger\n");
    e.write("scope/zz.rs", "fn bar() {}\nfn foowriter() {}\nfn _x() {}\n");
    e.write("scope/long.rs", &format!("let {}Needle = 1;\n", "w".repeat(76)));
    for i in 0..1_600 {
        e.write(&format!("scope/car/car_{i}.rs"), "fn other() {}\n");
        e.write(&format!("scope/empty/quartz_{i}.rs"), "");
    }
    e.write("scope/quartz.rs", "fn real() {}\n");
    // Every filler path contains `gen`, and only one file is named after it.
    e.write("scope/gen/500/gen.rs", "fn mango() {}\n");
    let queries: [&[&str]; 9] = [
        &["-n", "1", "gen"],
        &["bar"],
        &["def", "bar"],
        &["FooWriter"],
        &["needle"],
        &["quartz"],
        &["-C", "scope", "scope"],
        &["ocean", "tiger"],
        &["-n", "3", "filler"],
    ];
    let live: Vec<_> = queries.iter().map(|q| e.ok(q)).collect();
    assert!(live[..8].iter().all(|l| !l.contains("no ")), "{live:?}");
    let compare = |when: &str| {
        for (q, want) in queries.iter().zip(&live) {
            assert_eq!(&e.ok(q), want, "{when}: {q:?}");
        }
    };
    e.ok(&["index"]);
    compare("built");
    for f in ["scope/aa.rs", "scope/gen/0/w0.txt", "scope/zz.rs"] {
        let text = fs::read_to_string(e.root().join(f)).unwrap();
        e.write(f, &text);
    }
    assert!(e.ok(&["index"]).starts_with("refreshed"));
    compare("refreshed");
    assert!(e.run(&["def", "_x"]).1.contains("narrower root"));

    // Same size and modification time, different text.
    let p = e.root().join("scope/aa.rs");
    let before = fs::metadata(&p).unwrap().modified().unwrap();
    fs::write(&p, "// koala\n").unwrap();
    fs::File::options().write(true).open(&p).unwrap().set_modified(before).unwrap();
    e.ok(&["index"]);
    assert!(e.ok(&["koala"]).starts_with("scope/aa.rs:1-1"));
}

#[test]
fn owner_picks_the_right_method() {
    let e = Env::new();
    e.write("src/own.rs", "impl Drop for Open {\n    fn drop(&mut self) {\n        one()\n    }\n}\n\nimpl Drop for Slot<'_> {\n    fn drop(&mut self) {\n        two()\n    }\n}\n");
    assert!(e.ok(&["def", "Slot.drop"]).starts_with("src/own.rs:8-10\n"));
    assert!(e.ok(&["def", "Open::drop"]).starts_with("src/own.rs:2-4\n"));
    let out = e.ok(&["def", "Nobody.drop"]);
    assert!(out.starts_with("no drop inside Nobody. Elsewhere: src/own.rs:") && !out.contains("fn drop"), "{out}");
}

#[test]
fn import_only_matches_point_at_the_import() {
    let e = Env::new();
    e.write("src/imp.rs", &format!("{}use foo::bar::kettle;\n", "\n".repeat(50)));
    assert!(e.ok(&["kettle"]).starts_with("src/imp.rs:51-51"));
}

#[test]
fn hidden_files_stay_private() {
    let e = Env::new();
    e.write(".env", "SECRET_TOKEN=1\n");
    e.write(".git", "gitdir: /elsewhere\n");
    e.write(".github/workflows/ci.yml", "name: release_pipeline\n");
    assert_eq!(e.ok(&["SECRET_TOKEN"]).trim(), "no matches");
    assert_eq!(e.ok(&["gitdir"]).trim(), "no matches");
    assert!(e.ok(&["release", "pipeline"]).starts_with(".github/workflows/ci.yml:1-1"));
}

#[test]
fn definition_reads_files_with_invalid_utf8() {
    let e = Env::new();
    fs::write(e.root().join("src/mix.rs"), b"// \xff\xfe\n\nfn after_bad() {}\n").unwrap();
    assert!(e.ok(&["def", "after_bad"]).starts_with("src/mix.rs:3-3"));
}

#[test]
fn only_one_of_many_daemons_wins() {
    let e = Env::new();
    for _ in 0..20 {
        let mut all: Vec<_> =
            (0..6).map(|_| Daemon(e.cmd(&["daemon"]).stderr(Stdio::null()).spawn().unwrap())).collect();
        let t = Instant::now();
        let alive = |all: &mut Vec<Daemon>| {
            all.iter_mut().filter_map(|d| d.0.try_wait().unwrap().is_none().then_some(())).count()
        };
        while alive(&mut all) > 1 {
            assert!(t.elapsed() < Duration::from_secs(5), "two daemons are running");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(alive(&mut all), 1);
    }
}

#[test]
fn relay_answers_malformed_messages() {
    let e = Env::new();
    let mut p = e.cmd(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = p.stdin.take().unwrap();
    stdin.write_all(b"\xff\xfe\n{\"id\":2}\n{\"id\":9,\"result\":{}}\n{\"method\":\"notifications/x\"}\n").unwrap();
    writeln!(stdin, "{}", json!({"id": 3, "method": "initialize", "params": {"protocolVersion": "1999-01-01"}}))
        .unwrap();
    drop(stdin);
    let out: Vec<Value> =
        BufReader::new(p.stdout.take().unwrap()).lines().map(|l| serde_json::from_str(&l.unwrap()).unwrap()).collect();
    assert!(p.wait().unwrap().success());
    assert_eq!(out.len(), 3, "{out:?}");
    assert_eq!((&out[0]["error"]["code"], &out[1]["error"]["code"]), (&json!(-32700), &json!(-32600)));
    assert_eq!(out[2]["result"]["protocolVersion"], "2025-06-18");
}

#[test]
fn definition_keeps_a_docstring_body() {
    let e = Env::new();
    e.write("a.py", "def f():\n    \"\"\"One.\n\n    Two.\n    \"\"\"\n\n# next part\ndef g():\n    pass\n");
    assert!(e.ok(&["def", "f"]).starts_with("a.py:1-5\n"));
}

#[test]
fn odd_generics_do_not_stall_definition() {
    let e = Env::new();
    e.write("src/odd.rs", &"fn Foo<".repeat(125_000));
    e.write("src/odd2.rs", &"fn Foo<\n".repeat(100_000));
    let t = Instant::now();
    e.ok(&["def", "Foo"]);
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
}

/// Thousands of short files that use a name must not hide the one that defines it.
#[test]
fn index_keeps_the_defining_file() {
    let e = Env::new();
    for i in 0..18_000 {
        e.write(&format!("gen/{}/f{i}.txt", i / 500), &"filler text of an ordinary length\n".repeat(8));
    }
    for i in 0..2_100 {
        e.write(&format!("use/{}/U{i}.kt", i / 500), "import a.UserProfile\nval p = userId\n");
    }
    let rest = "// more text about other things\n".repeat(4);
    e.write("model/Models.kt", &format!("// UserProfile of an account\ndata class UserProfile(val id: Int)\n{rest}"));
    e.write("model/Keys.kt", &format!("{rest}val key = \"userid\"\n{rest}"));
    let queries: [&[&str]; 3] = [&["-n", "1", "UserProfile"], &["-n", "1", "userid"], &["def", "UserProfile"]];
    let live: Vec<_> = queries.iter().map(|q| e.ok(q)).collect();
    assert!(live[0].starts_with("model/Models.kt") && live[1].starts_with("model/Keys.kt"), "{live:?}");
    e.ok(&["index"]);
    for (q, want) in queries.iter().zip(&live) {
        assert_eq!(&e.ok(q), want, "{q:?}");
    }
}

#[test]
fn definitions_after_multiline_imports_are_found() {
    let e = Env::new();
    e.write("a.py", "from collections import (\n    Counter, defaultdict)\n\ndef tokenize_log():\n    pass\n");
    e.write("b.ts", "import {\n  Token,\n  Stream } from './t';\nexport function tokenizeAll() {\n  return 1;\n}\n");
    assert!(e.ok(&["def", "tokenize_log"]).starts_with("a.py:4-5"));
    assert!(e.ok(&["def", "tokenizeAll"]).starts_with("b.ts:4-6"));
}

#[test]
fn owner_is_found_among_many() {
    let e = Env::new();
    let text: String =
        (0..1_500).map(|i| format!("class Message{i}:\n    def serialize(self):\n        return {i}\n\n")).collect();
    e.write("gen.py", &text);
    assert!(e.ok(&["def", "Message1400.serialize"]).contains("return 1400"));
}

#[test]
fn methods_beat_locals_and_macros() {
    let e = Env::new();
    e.write(
        "hero.ts",
        "class Hero {\n\tstart() {\n\t\tlet draw = true;\n\t}\n\n\tprivate draw(t: number) {\n\t\tgo();\n\t}\n}\n",
    );
    e.write("a.c", "#define destroy destroy_all\n");
    e.write("b.c", "void destroy(int x)\n{\n  y();\n}\n");
    assert!(e.ok(&["def", "Hero.draw"]).starts_with("hero.ts:6-8"));
    assert!(e.ok(&["def", "destroy"]).starts_with("b.c:1-4"));
}

#[test]
fn large_source_files_are_read() {
    let e = Env::new();
    let filler = "fn filler() { work(); }\n".repeat(150_000);
    e.write("src/big.rs", &format!("{filler}fn needle_in_big_file() {{}}\n"));
    e.write("big.json", &format!("[\n{}\"quokka\"]", "1,\n".repeat(600_000)));
    assert!(e.ok(&["def", "needle_in_big_file"]).starts_with("src/big.rs:150001-150001"));
    assert!(e.ok(&["needle_in_big_file"]).contains("src/big.rs:"));
    assert_eq!(e.ok(&["quokka"]).trim(), "no matches");
}

#[test]
fn types_beat_their_destructors() {
    let e = Env::new();
    e.write("widget.h", "class Widget {\n public:\n  virtual ~Widget() {}\n};\n");
    e.write("widget.cpp", "Widget::~Widget() {\n  a();\n}\nWidget::Widget() {\n  b();\n}\n");
    e.write(
        "m.scala",
        "package object models {\n  class UserProfile {\n    def displayName(): Int = {\n      1\n    }\n  }\n}\n",
    );
    assert!(e.ok(&["def", "Widget"]).starts_with("widget.h:1-4"));
    assert!(e.ok(&["def", "UserProfile.displayName"]).starts_with("m.scala:3-5"));
}

#[test]
fn many_definitions_are_listed_not_guessed() {
    let e = Env::new();
    for i in 0..5 {
        e.write(
            &format!("src/m{i}.rs"),
            &format!("impl Server{i} {{\n    fn chat(&self) {{\n        body{i}();\n    }}\n}}\n"),
        );
    }
    let out = e.ok(&["def", "chat"]);
    assert!(out.starts_with("5 definitions of chat.") && !out.contains("body0"), "{out}");
    assert!(out.contains("src/m3.rs:2 [impl Server3] fn chat(&self)"), "{out}");
    assert!(e.ok(&["def", "Server3.chat"]).starts_with("src/m3.rs:2-4\n"));
    fs::remove_file(e.root().join("src/m0.rs")).unwrap();
    fs::remove_file(e.root().join("src/m1.rs")).unwrap();
    fs::remove_file(e.root().join("src/m2.rs")).unwrap();
    let out = e.ok(&["def", "chat"]);
    assert!(out.starts_with("2 equally good matches"), "{out}");
    assert!(out.contains("body3();") && out.contains("body4();"), "{out}");
}

#[test]
fn places_contain_their_match() {
    let e = Env::new();
    let body = "    step();\n".repeat(80);
    e.write("a.cs", &format!("public class LoginForm : Form\n{{\n{body}}}\n"));
    e.write("b.c", &format!("static int decode_frame(int x)\n{{\n#ifdef A\n{body}#endif\n}}\n"));
    e.write("c.rs", "// Reads the zebra crossing first.\n// More words.\nfn answer() {\n    go();\n}\n");
    assert!(e.ok(&["LoginForm"]).starts_with("a.cs:1-31 "), "{}", e.ok(&["LoginForm"]));
    assert!(e.ok(&["decode", "frame"]).starts_with("b.c:1-31 "), "{}", e.ok(&["decode", "frame"]));
    assert!(e.ok(&["zebra", "crossing"]).starts_with("c.rs:1-5 answer\n  1: "), "{}", e.ok(&["zebra", "crossing"]));
}

#[test]
fn tied_types_share_the_output() {
    let e = Env::new();
    for i in 0..3 {
        let methods: String = (0..80).map(|n| format!("  void method{n}() {{\n    a();\n  }}\n")).collect();
        e.write(&format!("p{i}/A{i}.java"), &format!("class Client {{\n{methods}}}\n"));
    }
    let out = e.ok(&["def", "Client"]);
    assert!(
        (0..3).all(|i| out.split(&format!("p{i}/A{i}.java")).nth(1).is_some_and(|s| s.contains("void method5()"))),
        "{out}"
    );
    for i in 0..4 {
        e.write(
            &format!("q/T{i}.java"),
            &format!("  class T{i} implements Runnable {{\n    public void run() {{}}\n  }}\n"),
        );
    }
    assert!(e.ok(&["def", "run"]).contains("[T2] public void run()"));
}

/// Starts daemons on one socket the way systemd does, and counts them.
struct Supervisor {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    starts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pid: std::sync::Arc<std::sync::atomic::AtomicI32>,
}

impl Supervisor {
    fn new(e: &Env, exe: PathBuf) -> Self {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        use std::sync::atomic::Ordering::SeqCst;
        let listener = std::os::unix::net::UnixListener::bind(e.dir.path().join("sock")).unwrap();
        let s = Self { stop: Default::default(), starts: Default::default(), pid: Default::default() };
        let (stop, starts, pid) = (s.stop.clone(), s.starts.clone(), s.pid.clone());
        std::thread::spawn(move || {
            while !stop.load(SeqCst) {
                starts.fetch_add(1, SeqCst);
                let fd = listener.as_raw_fd();
                let mut c = Command::new("sh");
                c.args(["-c", "LISTEN_PID=$$ LISTEN_FDS=1 exec \"$0\" daemon"]).arg(&exe);
                // SAFETY: dup2 and fcntl are async-signal-safe.
                unsafe {
                    c.pre_exec(move || {
                        if fd == 3 {
                            libc::fcntl(3, libc::F_SETFD, 0);
                        } else {
                            libc::dup2(fd, 3);
                        }
                        Ok(())
                    })
                };
                let mut child = c.spawn().unwrap();
                pid.store(child.id() as i32, SeqCst);
                child.wait().unwrap();
            }
        });
        s
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: the child is still running, because only its exit lets the thread store another pid.
        unsafe { libc::kill(self.pid.load(std::sync::atomic::Ordering::SeqCst), libc::SIGKILL) };
    }
}

#[test]
fn daemon_restarts_once_per_upgrade_and_never_for_other_copies() {
    let e = Env::new();
    let exe = e.dir.path().join("pawgrep");
    // Written under another name first, as a package manager does.
    let install = || {
        fs::copy(env!("CARGO_BIN_EXE_pawgrep"), e.dir.path().join("new")).unwrap();
        fs::rename(e.dir.path().join("new"), &exe).unwrap();
    };
    install();
    let old = fs::File::options().write(true).open(&exe).unwrap();
    old.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1)).unwrap();
    drop(old);
    let s = Supervisor::new(&e, exe.clone());
    let starts = || s.starts.load(std::sync::atomic::Ordering::SeqCst);
    // The client is a far newer copy at another path.
    for _ in 0..30 {
        assert!(e.ok(&["resume", "playback"]).starts_with("src/player.rs"));
    }
    assert_eq!(starts(), 1);
    install();
    for _ in 0..30 {
        assert!(e.ok(&["resume", "playback"]).starts_with("src/player.rs"));
    }
    assert_eq!(starts(), 2);
    fs::remove_file(&exe).unwrap();
    assert!(e.ok(&["resume", "playback"]).starts_with("src/player.rs"));
    assert_eq!(starts(), 2);
}

#[test]
fn refresh_skips_unreadable_directories() {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::new();
    let dir = e.root().join("src");
    let perms = fs::metadata(&dir).unwrap().permissions();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&dir).is_err() {
        assert!(e.ok(&["index"]).starts_with("built"));
        assert!(e.ok(&["index"]).starts_with("refreshed"));
    }
    fs::set_permissions(dir, perms).unwrap();
}

#[test]
fn unchanged_refresh_verifies_the_base_and_delta_without_rewriting_them() {
    use std::os::unix::fs::FileExt;
    use std::time::UNIX_EPOCH;
    let e = Env::new();
    e.fill();
    e.ok(&["index"]);
    let data = e.dir.path().join("data");
    let dir = index_files(&data)[0].parent().unwrap().to_owned();
    for has_delta in [false, true] {
        let base = dir.join("base.idx");
        let delta = dir.join("delta.idx");
        let newest = if has_delta { &delta } else { &base };
        fs::File::options().write(true).open(newest).unwrap().write_all_at(&0u64.to_le_bytes(), 8).unwrap();
        fs::File::open(&base).unwrap().set_modified(UNIX_EPOCH).unwrap();
        let segments = || (fs::read(&base).unwrap(), fs::read(&delta).ok());
        let before = segments();
        assert_eq!(before.1.is_some(), has_delta);
        assert!(e.ok(&["playback"]).contains("note: index is"));
        fs::create_dir(dir.join("blocked.tmp")).unwrap();
        assert!(!e.run(&["index"]).0);
        fs::remove_dir(dir.join("blocked.tmp")).unwrap();
        assert_eq!(fs::metadata(&base).unwrap().modified().unwrap(), UNIX_EPOCH);
        assert!(e.ok(&["index"]).contains(" 0 indexed, 0 replaced or removed, 0.0 MB written"));
        assert_eq!(segments(), before);
        assert!(!e.ok(&["playback"]).contains("note: index is"));
        if !has_delta {
            e.write("src/net.rs", "fn renamed_connector() {}");
            e.write("src/added.rs", "fn added_later() {}");
            fs::remove_file(e.root().join("src/player.rs")).unwrap();
            assert!(e.ok(&["index"]).contains(" 2 indexed, 2 replaced or removed"));
        }
    }
    assert!(e.ok(&["def", "renamed_connector"]).contains("src/net.rs"));
    assert!(e.ok(&["def", "added_later"]).contains("src/added.rs"));
    assert!(e.ok(&["def", "resume_playback"]).contains("no definition"));
}

#[test]
fn drop_respects_the_build_lock() {
    use std::os::fd::AsRawFd;
    let e = Env::new();
    e.ok(&["index"]);
    let dir = index_files(&e.dir.path().join("data"))[0].parent().unwrap().to_owned();
    let lock = fs::File::open(dir.join("lock")).unwrap();
    // SAFETY: the lock file stays open across the child process.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    assert!(!e.run(&["index", "--drop"]).0);
    assert!(dir.join("base.idx").exists());
    drop(lock);
    assert!(e.ok(&["index", "--drop"]).contains("deleted"));
}

#[test]
fn a_nested_repository_does_not_inherit_ignore_rules() {
    let e = Env::new();
    e.write(".gitignore", "*.rs\n");
    e.write("nested/.git/HEAD", "ref: refs/heads/main\n");
    e.write("nested/lib.rs", "fn quokka() {}");
    e.write("plain/lib.rs", "fn quokka() {}");
    assert!(e.ok(&["-C", "nested", "quokka"]).starts_with("lib.rs:1"));
    assert_eq!(e.ok(&["-C", "plain", "quokka"]).trim(), "no matches");
}

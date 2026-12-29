//! MCP over stdio. Each agent runs this small relay, and only tool calls reach the daemon.
use crate::daemon;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

pub fn tools() -> Value {
    let root = json!({"type": "string", "description": "Project directory, default cwd"});
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    json!([
        {
            "name": "search",
            "description": "Find where something is implemented when you don't know its name. Returns ranked path:line ranges. Use words the code would contain. For exact strings use rg.",
            "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}, "root": root, "limit": {"type": "integer", "description": "Default 5, max 20"}}, "required": ["query"]},
            "annotations": read_only,
        },
        {
            "name": "definition",
            "description": "Print the source of a function, type or constant by name. Replaces grep plus read.",
            "inputSchema": {"type": "object", "properties": {"symbol": {"type": "string", "description": "`name` or `Owner.name`"}, "root": root}, "required": ["symbol"]},
            "annotations": read_only,
        },
    ])
}

fn respond(id: &Value, result: Result<Value, (i32, String)>) -> Value {
    match result {
        Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    }
}

/// Answer one message, or `None` for a notification.
pub fn handle(msg: &Value, cwd: &Path) -> Option<Value> {
    let id = msg.get("id")?;
    // A reply to a request this server never sends.
    let method = msg.get("method")?.as_str()?;
    let params = &msg["params"];
    Some(respond(
        id,
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "pawgrep", "version": env!("CARGO_PKG_VERSION")},
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tools()})),
            "tools/call" => {
                let (text, failed) =
                    match daemon::call(params["name"].as_str().unwrap_or(""), &params["arguments"], cwd) {
                        Ok(t) => (t, false),
                        Err(e) => (e, true),
                    };
                Ok(json!({"content": [{"type": "text", "text": text}], "isError": failed}))
            }
            _ => Err((-32601, format!("unknown method {method}"))),
        },
    ))
}

pub fn serve() -> io::Result<()> {
    daemon::build_time();
    let cwd = Arc::new(std::env::current_dir()?);
    let out = Arc::new(Mutex::new(io::stdout()));
    let mut calls: Vec<std::thread::JoinHandle<()>> = Vec::new();
    for line in io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let write = {
            let out = out.clone();
            move |v: Value| {
                let mut o = out.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                // The agent is gone when this fails, and stdin closes next.
                let _ = writeln!(o, "{v}").and_then(|()| o.flush());
            }
        };
        let msg: Value = match serde_json::from_str(&line) {
            Ok(m) => m,
            Err(e) => {
                write(respond(&Value::Null, Err((-32700, e.to_string()))));
                continue;
            }
        };
        if msg["method"] == "tools/call" {
            let cwd = cwd.clone();
            calls.retain(|c| !c.is_finished());
            calls.push(std::thread::spawn(move || {
                if let Some(r) = handle(&msg, &cwd) {
                    write(r);
                }
            }));
        } else if let Some(r) = handle(&msg, &cwd) {
            write(r);
        }
    }
    for c in calls {
        let _ = c.join();
    }
    Ok(())
}

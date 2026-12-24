mod live;
mod render;
mod resources;
mod schema;
mod shelf;
mod tools;

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};

use crate::ui::task::Job;

pub const ARG: &str = "--mcp";
pub const SERVER_NAME: &str = "switchboard";

const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const SERVER_KEY: &str = "io.modelcontextprotocol/serverInfo";
const LONGEST_MESSAGE: u64 = 4 << 20;
const TIME_TO_STOP: Duration = Duration::from_secs(3);
const LISTS_FRESH_MS: u64 = 3_600_000;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const UNKNOWN_METHOD: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const UNSUPPORTED_VERSION: i64 = -32022;

const INSTRUCTIONS: &str = "Switchboard records gameplay on this Windows PC. Instant Replay keeps the last seconds in a buffer that save_clip writes to disk; sessions record from start to stop. \
Clips are MP4 files with separate Game, Chat and Microphone tracks, named by file. Start with get_status or list_clips. To understand what happens in a clip, combine view_clip (pictures), \
transcribe_clip (speech) and find_moments (laughing, shouting, loud parts). All times are seconds from the start of the clip. Exports never change the original. \
The user may be playing a game right now: exports, transcripts and find_moments use the PC's processor and graphics card, so run them one at a time.";

fn this_exe() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "Switchboard.exe".into())
}

pub fn claude_code() -> String {
    format!("claude mcp add --scope user {SERVER_NAME} \"--\" \"{}\" {ARG}", this_exe())
}

pub fn codex() -> String {
    format!("codex mcp add {SERVER_NAME} \"--\" \"{}\" {ARG}", this_exe())
}

pub fn json_entry() -> String {
    let entry = json!({ "mcpServers": { SERVER_NAME: { "command": this_exe(), "args": [ARG] } } });
    serde_json::to_string_pretty(&entry).unwrap_or_default()
}

pub(crate) struct Failure {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl Failure {
    fn new(code: i64, message: impl Into<String>) -> Failure {
        Failure { code, message: message.into(), data: None }
    }

    fn params(message: impl Into<String>) -> Failure {
        Failure::new(INVALID_PARAMS, message)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Calls {
    running: Mutex<HashMap<String, Arc<Job>>>,
    finished: Condvar,
}

impl Calls {
    fn cancel(&self, id: &str) {
        if let Some(job) = lock(&self.running).get(id) {
            job.cancel().store(true, Ordering::Relaxed);
        }
    }

    fn finish(&self, id: &str) {
        lock(&self.running).remove(id);
        self.finished.notify_all();
    }

    fn stop_all(&self) {
        let running = lock(&self.running);
        running.values().for_each(|job| job.cancel().store(true, Ordering::Relaxed));
        let _ = self.finished.wait_timeout_while(running, TIME_TO_STOP, |r| !r.is_empty());
    }
}

fn write(message: &Value) {
    let mut line = message.to_string();
    line.push('\n');
    let mut out = std::io::stdout().lock();
    if out.write_all(line.as_bytes()).and_then(|()| out.flush()).is_err() {
        std::process::exit(0);
    }
}

fn reply(id: &Value, modern: bool, outcome: Result<Value, Failure>) {
    write(&match outcome {
        Ok(mut result) => {
            if modern {
                result["resultType"] = json!("complete");
                result["_meta"][SERVER_KEY] = server_info();
            }
            json!({ "jsonrpc": "2.0", "id": id, "result": result })
        }
        Err(f) => {
            let mut error = json!({ "code": f.code, "message": f.message });
            if let Some(data) = f.data {
                error["data"] = data;
            }
            json!({ "jsonrpc": "2.0", "id": id, "error": error })
        }
    });
}

fn server_info() -> Value {
    json!({ "name": SERVER_NAME, "title": "Switchboard", "version": crate::update::CURRENT })
}

fn capabilities() -> Value {
    json!({ "tools": {}, "resources": {}, "prompts": {} })
}

fn cacheable(mut result: Value, modern: bool, fresh_ms: u64) -> Value {
    if modern {
        result["ttlMs"] = json!(fresh_ms);
        result["cacheScope"] = json!("private");
    }
    result
}

fn keep_streams_private() {
    use windows::Win32::Foundation::{HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};
    use windows::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        if let Ok(handle) = unsafe { GetStdHandle(stream) } {
            let _ = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) };
        }
    }
}

pub fn run() -> anyhow::Result<()> {
    keep_streams_private();
    let calls = Arc::new(Calls::default());
    let mut input = std::io::stdin().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        match input.by_ref().take(LONGEST_MESSAGE).read_until(b'\n', &mut line) {
            Ok(n) if n > 0 => {}
            _ => break,
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Value>(&line) {
            Ok(Value::Array(batch)) => batch.into_iter().for_each(|m| receive(m, &calls)),
            Ok(message) => receive(message, &calls),
            Err(e) => reply(&Value::Null, false, Err(Failure::new(PARSE_ERROR, format!("That isn't valid JSON: {e}")))),
        }
    }
    calls.stop_all();
    std::process::exit(0);
}

fn receive(message: Value, calls: &Arc<Calls>) {
    let Some(method) = message["method"].as_str().map(str::to_string) else {
        if message.get("result").is_none() && message.get("error").is_none() {
            reply(&message["id"], false, Err(Failure::new(INVALID_REQUEST, "A request needs a method")));
        }
        return;
    };
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
    let Some(id) = message.get("id").filter(|id| !id.is_null()).cloned() else {
        if method == "notifications/cancelled" {
            calls.cancel(&params["requestId"].to_string());
        }
        return;
    };
    let version = params["_meta"][VERSION_KEY].as_str();
    let modern = version == Some(MODERN) || method == "server/discover";
    if let Some(asked) = version.filter(|v| *v != MODERN && !LEGACY.contains(v)) {
        let supported: Vec<&str> = std::iter::once(MODERN).chain(LEGACY).collect();
        let data = Some(json!({ "supported": supported, "requested": asked }));
        return reply(&id, false, Err(Failure { code: UNSUPPORTED_VERSION, message: "Unsupported protocol version".into(), data }));
    }
    match method.as_str() {
        "tools/call" | "resources/read" => start(id, method, params, modern, calls),
        _ => reply(&id, modern, answer(&method, &params, modern)),
    }
}

fn answer(method: &str, params: &Value, modern: bool) -> Result<Value, Failure> {
    let list = |name: &str, items: Value| Ok(cacheable(json!({ name: items }), modern, LISTS_FRESH_MS));
    match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = LEGACY.iter().find(|v| **v == asked).unwrap_or(&LEGACY[0]);
            Ok(json!({ "protocolVersion": version, "capabilities": capabilities(), "serverInfo": server_info(), "instructions": INSTRUCTIONS }))
        }
        "server/discover" => {
            let supported: Vec<&str> = std::iter::once(MODERN).chain(LEGACY).collect();
            Ok(cacheable(json!({ "supportedVersions": supported, "capabilities": capabilities(), "instructions": INSTRUCTIONS }), true, LISTS_FRESH_MS))
        }
        "ping" => Ok(json!({})),
        "tools/list" => list("tools", schema::tools()),
        "resources/list" => list("resources", resources::list()),
        "resources/templates/list" => list("resourceTemplates", resources::templates()),
        "prompts/list" => list("prompts", schema::prompts()),
        "prompts/get" => schema::prompt(params["name"].as_str().unwrap_or_default(), &params["arguments"]),
        other => Err(Failure::new(UNKNOWN_METHOD, format!("Unknown method {other}"))),
    }
}

fn start(id: Value, method: String, params: Value, modern: bool, calls: &Arc<Calls>) {
    let token = params["_meta"].get("progressToken").filter(|t| t.is_string() || t.is_number()).cloned();
    let step = AtomicU64::new(0);
    let job = Arc::new(Job::new(move |stage, fraction| {
        let Some(token) = &token else { return };
        let message = match fraction {
            Some(f) => format!("{stage} \u{b7} {:.0}%", f * 100.0),
            None => stage.to_string(),
        };
        let progress = step.fetch_add(1, Ordering::Relaxed) + 1;
        write(&json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": { "progressToken": token, "progress": progress, "message": message } }));
    }));
    let key = id.to_string();
    lock(&calls.running).insert(key.clone(), job.clone());
    let calls_here = calls.clone();
    let (id_here, key_here) = (id.clone(), key.clone());
    let spawned = std::thread::Builder::new().name("mcp-call".into()).spawn(move || {
        let work = std::panic::AssertUnwindSafe(|| match method.as_str() {
            "tools/call" => tools::call(&params, &job),
            _ => resources::read(&params, &job).map(|r| cacheable(r, modern, 0)),
        });
        let outcome = std::panic::catch_unwind(work)
            .unwrap_or_else(|_| Err(Failure::new(-32603, "Switchboard ran into a problem. Details are in its mcp.log")));
        if !job.cancel().load(Ordering::Relaxed) {
            reply(&id_here, modern, outcome);
        }
        calls_here.finish(&key_here);
    });
    if spawned.is_err() {
        calls.finish(&key);
        reply(&id, modern, Err(Failure::new(-32603, "Windows couldn't start another task")));
    }
}

//! MCP server on stdin/stdout. Hand-written because it is small: one JSON
//! message per line and tools only.
//!
//! It speaks both current styles of the protocol. From 2026-07-28 on, every
//! request names its version in `_meta` and there is no handshake; clients
//! before that open with `initialize`.
//!
//! Only protocol messages may reach stdout, so nothing here prints.

use crate::cli::Cmd;
use crate::commands::{self, Ctx};
use crate::prune::{self, Caller};
use crate::render::Paint;
use crate::scan::{By, Progress};
use crate::system::ProcSort;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Versions that work without a handshake.
const MODERN: [&str; 1] = ["2026-07-28"];
/// Versions that start with `initialize`, newest first.
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const UNSUPPORTED_VERSION: i64 = -32022;

/// Walking a drive is heavy; more at once would only slow all of them.
const MAX_SCANS: usize = 2;
/// One MCP message is a single line; cap it.
const MAX_LINE: usize = 1 << 20;
const MAX_CALLS: usize = 8;
/// After the client hangs up, how long running calls may still finish.
const GRACE: Duration = Duration::from_secs(2);
const PROGRESS_EVERY: Duration = Duration::from_secs(2);

const INSTRUCTIONS: &str = "\
nodewatch measures the machine this server runs on. Use it when a disk is full \
or filling, when the machine is slow or hot, or to find what uses space and what \
is safe to delete. Start with machine_report: it lists problems, most urgent \
first. To find what fills a drive, call scan_path on it, then on its biggest \
folder. Results with complete:false are minimums, and null means not known, never \
zero; say so when you report them. The `next` commands in results are for a \
shell; the matching tools here give the same answers.";

struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

fn rpc(code: i64, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
        data: None,
    }
}

/// How the client of one request talks.
#[derive(Clone, Copy, PartialEq)]
enum Era {
    Modern,
    Legacy,
}

/// A call in progress.
struct Running {
    cancel: Arc<AtomicBool>,
    /// Counts towards MAX_CALLS. A batch runs one by one, so it counts once.
    counted: bool,
}

struct Server<W: Write + Send + 'static> {
    out: Arc<Mutex<W>>,
    /// Built once: the definitions are static for the server's life.
    tool_defs: Vec<Value>,
    allow_prune: bool,
    /// Version agreed in `initialize`, if there was one.
    session: Mutex<Option<String>>,
    /// Calls the client is waiting for, by id. A cancelled one leaves at once.
    running: Mutex<HashMap<String, Running>>,
    /// Threads that still have something to finish or send.
    busy: AtomicUsize,
    /// Deletions in progress; these are never cut off.
    deleting: AtomicUsize,
    /// Ids this session has planned (via plan_cleanup). apply_cleanup
    /// only deletes ids that were planned first, so a model cannot
    /// jump from list_cleanup straight to deletion.
    planned: Mutex<std::collections::HashSet<String>>,
    closing: AtomicBool,
    scans: AtomicUsize,
}

/// Serve until the client closes stdin.
pub fn serve<R: BufRead, W: Write + Send + 'static>(mut input: R, output: W, allow_prune: bool) {
    let server = Arc::new(Server {
        out: Arc::new(Mutex::new(output)),
        tool_defs: tools(allow_prune),
        allow_prune,
        session: Mutex::new(None),
        running: Mutex::new(HashMap::new()),
        busy: AtomicUsize::new(0),
        deleting: AtomicUsize::new(0),
        planned: Mutex::new(std::collections::HashSet::new()),
        closing: AtomicBool::new(false),
        scans: AtomicUsize::new(0),
    });
    let mut line = Vec::new();
    loop {
        line.clear();
        // Read one line with fill_buf/consume, stopping as soon as
        // MAX_LINE is exceeded, so a newline-free stream cannot
        // force unbounded allocation.
        let mut eof = false;
        let mut too_long = false;
        loop {
            let buf = match input.fill_buf() {
                Ok(b) => b,
                Err(_) => {
                    eof = true;
                    break;
                }
            };
            if buf.is_empty() {
                eof = true;
                break;
            }
            let (take, is_line) = match buf.iter().position(|b| *b == b'\n') {
                Some(i) => (i + 1, true),
                None => (buf.len(), false),
            };
            if !is_line && line.len() + take > MAX_LINE {
                too_long = true;
            }
            line.extend_from_slice(&buf[..take]);
            input.consume(take);
            if is_line || too_long {
                break;
            }
        }
        if eof && line.is_empty() {
            break;
        }
        if too_long {
            let _ = server.send(&reply(None, Err(rpc(PARSE_ERROR, "line too long"))));
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if !server.receive(&line) {
            break; // nobody is reading our answers
        }
    }
    // A deletion stops after the item it is on, and that is waited for: an
    // item must not be left half deleted, or deleted but not logged.
    server.closing.store(true, Ordering::SeqCst);
    let end = Instant::now() + GRACE;
    let busy = || server.busy.load(Ordering::Acquire) > 0;
    let deleting = || server.deleting.load(Ordering::SeqCst) > 0;
    while deleting() || busy() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    for r in server.running.lock().unwrap().values() {
        r.cancel.store(true, Ordering::Relaxed);
    }
}

impl<W: Write + Send + 'static> Server<W> {
    /// Write one message. False if the client is gone.
    fn send(&self, msg: &Value) -> bool {
        let mut out = self.out.lock().unwrap();
        writeln!(out, "{msg}").and_then(|_| out.flush()).is_ok()
    }

    /// Handle one line. False if the client is gone.
    fn receive(self: &Arc<Self>, line: &[u8]) -> bool {
        let msg: Value = match serde_json::from_slice(line) {
            Ok(v) => v,
            Err(e) => {
                let e = rpc(PARSE_ERROR, format!("Parse error: {e}"));
                return self.send(&reply(None, Err(e)));
            }
        };
        if let Value::Array(batch) = msg {
            return self.batch(batch);
        }
        // Tools can take a while; everything else is answered at once, so
        // that a cancellation or a ping is never stuck behind a scan.
        if msg["method"] == "tools/call" && is_id(&msg["id"]) {
            return self.start_call(msg);
        }
        match self.answer(&msg) {
            Some(r) => self.send(&r),
            None => true,
        }
    }

    /// Batches exist only in 2025-03-26, which requires them.
    fn batch(self: &Arc<Self>, batch: Vec<Value>) -> bool {
        let allowed = self.session.lock().unwrap().as_deref() == Some("2025-03-26");
        if !allowed || batch.is_empty() {
            let e = rpc(INVALID_REQUEST, "Batches are not supported");
            return self.send(&reply(None, Err(e)));
        }
        // Every call is registered before any runs, so all can be cancelled.
        // Replies are kept in request order: a registration error must
        // not overtake a slower successful call.
        let mut work: Vec<(usize, Value, Option<Arc<AtomicBool>>)> = Vec::new();
        let mut slots: Vec<Option<Value>> = Vec::new();
        for msg in batch {
            let slot = slots.len();
            if msg["method"] == "tools/call" && is_id(&msg["id"]) {
                let first = !work.iter().any(|(_, _, c)| c.is_some());
                match self.register(&msg["id"], first) {
                    Ok(cancel) => {
                        work.push((slot, msg, Some(cancel)));
                        slots.push(None);
                    }
                    Err(e) => {
                        slots.push(Some(reply(Some(&msg["id"]), Err(e))));
                    }
                }
            } else {
                work.push((slot, msg, None));
                slots.push(None);
            }
        }
        self.spawn(move |server| {
            for (slot, msg, cancel) in work {
                slots[slot] = match cancel {
                    Some(cancel) => server.finish_call(&msg, &cancel),
                    None => server.answer(&msg),
                };
            }
            let replies: Vec<Value> = slots.into_iter().flatten().collect();
            if !replies.is_empty() {
                server.send(&Value::Array(replies));
            }
        });
        true
    }

    /// Do something on another thread that the server waits for at the end.
    fn spawn(self: &Arc<Self>, work: impl FnOnce(&Self) + Send + 'static) {
        self.busy.fetch_add(1, Ordering::AcqRel);
        let server = self.clone();
        std::thread::spawn(move || {
            work(&server);
            server.busy.fetch_sub(1, Ordering::AcqRel);
            // Told to end while deleting; that is done and answered now.
            if crate::stop::requested() && server.deleting.load(Ordering::SeqCst) == 0 {
                std::process::exit(0);
            }
        });
    }

    /// Take note of a call, so that it can be cancelled.
    fn register(&self, id: &Value, counted: bool) -> Result<Arc<AtomicBool>, RpcError> {
        let mut running = self.running.lock().unwrap();
        if running.contains_key(&id.to_string()) {
            return Err(rpc(INVALID_REQUEST, "This id is already in use"));
        }
        if counted && running.values().filter(|r| r.counted).count() >= MAX_CALLS {
            let why = "Too many calls at once; wait for one to finish";
            return Err(rpc(INVALID_REQUEST, why));
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let r = Running {
            cancel: cancel.clone(),
            counted,
        };
        running.insert(id.to_string(), r);
        Ok(cancel)
    }

    /// Run a registered call. No reply if it was cancelled meanwhile.
    fn finish_call(&self, msg: &Value, cancel: &Arc<AtomicBool>) -> Option<Value> {
        let work = std::panic::AssertUnwindSafe(|| self.handle(msg, cancel));
        let result = std::panic::catch_unwind(work)
            .unwrap_or_else(|_| Err(rpc(INTERNAL_ERROR, "Internal error")));
        // Free the id before replying: a client may use it again right away.
        let mut running = self.running.lock().unwrap();
        let key = msg["id"].to_string();
        if running
            .get(&key)
            .is_some_and(|r| Arc::ptr_eq(&r.cancel, cancel))
        {
            running.remove(&key);
        }
        (!cancel.load(Ordering::Relaxed)).then(|| reply(Some(&msg["id"]), result))
    }

    /// Run a tool on its own thread.
    fn start_call(self: &Arc<Self>, msg: Value) -> bool {
        let cancel = match self.register(&msg["id"], true) {
            Ok(c) => c,
            Err(e) => return self.send(&reply(Some(&msg["id"]), Err(e))),
        };
        self.spawn(move |server| {
            if let Some(r) = server.finish_call(&msg, &cancel) {
                server.send(&r);
            }
        });
        true
    }

    /// The reply to one message, or None if it wants none.
    fn answer(&self, msg: &Value) -> Option<Value> {
        let id = &msg["id"];
        if msg["method"].is_string() && msg.get("id").is_none() {
            self.notified(msg);
            return None;
        }
        // An answer to a request; we never send any.
        if msg.get("method").is_none() && (msg.get("result").or(msg.get("error"))).is_some() {
            return None;
        }
        if msg["jsonrpc"] != "2.0" || !msg["method"].is_string() || !is_id(id) {
            let e = rpc(INVALID_REQUEST, "Not a JSON-RPC 2.0 request");
            return Some(reply(Some(id).filter(|i| is_id(i)), Err(e)));
        }
        let result = self.handle(msg, &AtomicBool::new(false));
        Some(reply(Some(id), result))
    }

    fn notified(&self, msg: &Value) {
        if msg["method"] == "notifications/cancelled" {
            let key = msg["params"]["requestId"].to_string();
            if let Some(r) = self.running.lock().unwrap().remove(&key) {
                r.cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    fn handle(&self, msg: &Value, cancel: &AtomicBool) -> Result<Value, RpcError> {
        if msg["jsonrpc"] != "2.0" {
            return Err(rpc(INVALID_REQUEST, "Not a JSON-RPC 2.0 request"));
        }
        let method = msg["method"].as_str().unwrap_or_default();
        let params = &msg["params"];
        if method == "initialize" {
            return Ok(self.initialize(params));
        }
        let era = self.era(method, params)?;
        let mut result = match (method, era) {
            ("ping", _) => json!({}),
            ("server/discover", Era::Modern) => json!({
                "supportedVersions": all_versions(),
                "capabilities": { "tools": {} },
                "instructions": INSTRUCTIONS,
                "ttlMs": 3_600_000,
                "cacheScope": "public",
            }),
            ("tools/list", _) => {
                let mut r = json!({ "tools": self.tool_defs });
                if era == Era::Modern {
                    r["ttlMs"] = json!(300_000);
                    r["cacheScope"] = json!("public");
                }
                r
            }
            ("tools/call", _) => self.call(params, cancel)?,
            _ => {
                return Err(rpc(METHOD_NOT_FOUND, format!("Method not found: {method}")));
            }
        };
        if era == Era::Modern {
            result["resultType"] = json!("complete");
            result["_meta"] = json!({ "io.modelcontextprotocol/serverInfo": server_info() });
        }
        Ok(result)
    }

    fn initialize(&self, params: &Value) -> Value {
        let asked = params["protocolVersion"].as_str().unwrap_or_default();
        let version = if LEGACY.contains(&asked) {
            asked
        } else {
            LEGACY[0]
        };
        *self.session.lock().unwrap() = Some(version.to_string());
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": server_info(),
            "instructions": INSTRUCTIONS,
        })
    }

    fn era(&self, method: &str, params: &Value) -> Result<Era, RpcError> {
        const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
        const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
        let meta = &params["_meta"];
        let Some(version) = meta.get(VERSION) else {
            // A ping may come before the handshake.
            if self.session.lock().unwrap().is_some() || method == "ping" {
                return Ok(Era::Legacy);
            }
            return Err(rpc(
                INVALID_PARAMS,
                format!("Missing _meta[\"{VERSION}\"]; or call initialize first"),
            ));
        };
        if !version.as_str().is_some_and(|v| MODERN.contains(&v)) {
            return Err(RpcError {
                data: Some(json!({ "supported": all_versions(), "requested": version })),
                ..rpc(UNSUPPORTED_VERSION, "Unsupported protocol version")
            });
        }
        if !meta[CAPABILITIES].is_object() {
            return Err(rpc(
                INVALID_PARAMS,
                format!("Missing _meta[\"{CAPABILITIES}\"]"),
            ));
        }
        Ok(Era::Modern)
    }

    fn call(&self, params: &Value, cancel: &AtomicBool) -> Result<Value, RpcError> {
        let name = params["name"].as_str().unwrap_or_default();
        let empty = Map::new();
        let args = match &params["arguments"] {
            Value::Null => &empty,
            Value::Object(o) => o,
            _ => return Err(rpc(INVALID_PARAMS, "arguments must be an object")),
        };
        // tool_defs omits apply_cleanup when read-only. Unknown names are
        // protocol errors; apply_cleanup on a read-only server is a
        // fixable mistake, so it gets the same friendly result as before.
        if !self.allow_prune
            && (name == "apply_cleanup"
                || name == "quarantine_cleanup"
                || name == "restore_quarantine"
                || name == "purge_quarantine")
        {
            let ids: Vec<String> = params["arguments"]["ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            let flags: Vec<String> = ids
                .iter()
                .map(|i| format!("--id {}", crate::doctor::quote(i)))
                .collect();
            return Ok(json!({
                "content": [{ "type": "text", "text": format!(
                    "This server is read-only and deleted nothing. The user can run: nodewatch prune --apply {}",
                    flags.join(" ")
                ) }],
                "isError": true,
            }));
        }
        let Some(tool) = self.tool_defs.iter().find(|t| t["name"] == name) else {
            return Err(rpc(INVALID_PARAMS, format!("Unknown tool: {name}")));
        };
        // Mistakes the model can fix are results, not protocol errors.
        let token = params["_meta"].get("progressToken");
        Ok(match self.run_tool(name, tool, args, cancel, token) {
            Ok(v) => json!({
                "content": [{ "type": "text", "text": v.to_string() }],
                "structuredContent": v,
            }),
            Err(why) => json!({
                "content": [{ "type": "text", "text": why }],
                "isError": true,
            }),
        })
    }

    fn run_tool(
        &self,
        name: &str,
        tool: &Value,
        args: &Map<String, Value>,
        cancel: &AtomicBool,
        progress_token: Option<&Value>,
    ) -> Result<Value, String> {
        check_args(&tool["inputSchema"], args)?;
        let text = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
        let num = |k: &str, default: u64| args.get(k).and_then(whole).unwrap_or(default);
        let path = text("path");
        if path
            .as_ref()
            .is_some_and(|p| !std::path::Path::new(p).is_absolute())
        {
            return Err("path must be absolute, such as /home".into());
        }
        // The key to put an array under: results must be objects.
        let (cmd, wrap) = match name {
            "machine_report" => (Cmd::Report, None),
            "scan_path" => (
                Cmd::Scan {
                    path,
                    top: num("top", 10) as usize,
                    files: num("files", 10) as usize,
                    depth: num("depth", 1) as u8,
                    by: match text("rank_by").as_deref() {
                        Some("files") => By::Files,
                        _ => By::Size,
                    },
                    timeout: Some(num("timeout_secs", 45)),
                },
                None,
            ),
            "top_writers" => (
                Cmd::Writers {
                    path,
                    sample: num("sample_secs", 2),
                    top: num("top", 10) as usize,
                },
                None,
            ),
            "disk_growth" => (
                Cmd::History {
                    since: text("since").unwrap_or_else(|| "24h".into()),
                    last: None,
                },
                None,
            ),
            "system_info" => (
                Cmd::Sys {
                    procs: num("processes", 10) as usize,
                    by: match text("rank_by").as_deref() {
                        Some("memory") => ProcSort::Mem,
                        _ => ProcSort::Cpu,
                    },
                },
                None,
            ),
            "drive_health" => (Cmd::Smart, Some("drives")),
            "io_rates" => (Cmd::Io, Some("drives")),
            "net_status" => (Cmd::Net, None),
            "forecast" => {
                // Least-squares forecast over all saved snapshots, plus
                // 7-day median+MAD baselines. No new sampling: history
                // written by report/status is the input.
                let snaps = crate::state::load().map_err(|e| format!("{e:#}"))?;
                let readings = crate::disk::readings().map_err(|e| format!("{e:#}"))?;
                let stats: Vec<crate::disk::Stats> = readings
                    .mounts
                    .into_iter()
                    .filter(|s| s.alias_of.is_none())
                    .collect();
                let now = crate::state::now_unix();
                let forecasts = crate::state::forecast(&snaps, &stats, now);
                let baselines = crate::state::baselines(&snaps, 7 * 86_400);
                let v = json!({
                    "schema_version": 1,
                    "forecasts": forecasts,
                    "baselines": baselines,
                    "snapshots_available": snaps.len(),
                });
                return Ok(v);
            }
            "list_cleanup" => (
                Cmd::Prune {
                    apply: false,
                    ids: Vec::new(),
                    all: false,
                    yes: false,
                    quarantine: false,
                    list: false,
                },
                None,
            ),
            "plan_cleanup" => {
                // Dry-run: re-list and return exactly what would be
                // deleted, recording the ids in this session's
                // allowlist. Deletes nothing.
                let ids: Vec<String> = args["ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                let cands = prune::candidates(cancel);
                let selected = prune::select(cands, &ids).map_err(|id| {
                    format!("Nothing planned: {id} is not listed. Call list_cleanup again.")
                })?;
                let total: u64 = selected.iter().filter_map(|c| c.bytes).sum();
                {
                    let mut planned = self.planned.lock().unwrap();
                    for c in &selected {
                        planned.insert(c.id.clone());
                    }
                }
                return Ok(json!({
                    "planned": selected,
                    "total_bytes": total,
                    "next": "Show the user these ids, sizes and consequences and get agreement, then call apply_cleanup with the same ids and confirm: true.",
                }));
            }
            "apply_cleanup" => {
                let work = || self.apply_cleanup(args, cancel, false);
                let started = Instant::now();
                let status = || (started.elapsed().as_secs(), "deleting".to_string());
                return match progress_token {
                    Some(token) => self.with_progress(token, status, cancel, work),
                    None => work(),
                };
            }
            "quarantine_cleanup" => {
                // Same plan/confirm gate as apply_cleanup, but moves
                // StaleTmp items into quarantine instead of deleting.
                let work = || self.apply_cleanup(args, cancel, true);
                let started = Instant::now();
                let status = || (started.elapsed().as_secs(), "quarantining".to_string());
                return match progress_token {
                    Some(token) => self.with_progress(token, status, cancel, work),
                    None => work(),
                };
            }
            "list_quarantine" => {
                let out = crate::commands::quarantine_listing();
                return Ok(out.json);
            }
            "plan_purge_quarantine" => {
                let older_than = text("older_than").unwrap_or_else(|| "7d".into());
                let secs = crate::when::parse_span(&older_than).map_err(|e| format!("{e:#}"))?;
                let out = crate::commands::purge_plan(std::time::Duration::from_secs(secs));
                return Ok(out.json);
            }
            "purge_quarantine" => {
                if !self.allow_prune {
                    return Err(
                        "This server is read-only and purged nothing. The user can run: nodewatch purge-quarantine --older-than 7d --apply --yes"
                            .into(),
                    );
                }
                if args.get("confirm").and_then(Value::as_bool) != Some(true) {
                    return Err(
                        "Nothing purged: confirm is not true. Call plan_purge_quarantine, show the user the plan, and only then call purge_quarantine with confirm: true."
                            .into(),
                    );
                }
                let older_than = text("older_than").unwrap_or_else(|| "7d".into());
                let secs = crate::when::parse_span(&older_than).map_err(|e| format!("{e:#}"))?;
                let items = crate::prune::quarantine_items();
                let planned =
                    crate::prune::purge_plan(&items, std::time::Duration::from_secs(secs));
                let names: Vec<String> = planned.iter().map(|i| i.name.clone()).collect();
                if names.is_empty() {
                    return Ok(json!({ "purged": [], "note": "nothing to purge" }));
                }
                let _deleting = Held::take(&self.deleting, 1)
                    .ok_or("a deletion is already running; wait for it to finish")?;
                let _critical = crate::stop::Critical::enter();
                let ended = || {
                    cancel.load(Ordering::Relaxed)
                        || self.closing.load(Ordering::SeqCst)
                        || crate::stop::requested()
                };
                let stop = AtomicBool::new(ended());
                let applied = std::thread::scope(|s| {
                    let work =
                        s.spawn(|| crate::prune::purge_quarantine(&names, Caller::Mcp, &stop));
                    while !work.is_finished() {
                        stop.store(ended(), Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    work.join()
                });
                let applied = applied.map_err(|_| "failed while purging; see prune.jsonl")?;
                return Ok(crate::commands::prune_applied(&applied).json);
            }
            "restore_quarantine" => {
                if !self.allow_prune {
                    return Err(
                        "This server is read-only and restored nothing. The user can run: nodewatch restore <name>"
                            .into(),
                    );
                }
                let name = args["name"].as_str().unwrap_or_default();
                let dest = crate::state::restore(name).map_err(|e| format!("{e:#}"))?;
                let _ = crate::state::append_prune(&serde_json::json!({
                    "time": crate::when::rfc3339(crate::state::now_unix()),
                    "caller": "mcp",
                    "event": "restored",
                    "item": { "name": name, "to": dest.to_string_lossy() },
                }));
                return Ok(json!({ "restored": dest.to_string_lossy() }));
            }
            _ => return Err(format!("{name} is not implemented")),
        };
        let _slot = match name {
            "scan_path" => Some(Held::take(&self.scans, MAX_SCANS).ok_or(
                "Two scans are already running. Wait for them to finish, then try again.",
            )?),
            _ => None,
        };
        let progress = Progress::default();
        let ctx = Ctx {
            paint: Paint(false),
            json: true,
            cancel,
            progress: &progress,
        };
        let result = match progress_token {
            Some(token) if name == "scan_path" => {
                let status = || {
                    let n = progress.entries.load(Ordering::Relaxed);
                    let size = crate::disk::human(progress.bytes.load(Ordering::Relaxed));
                    (n, format!("{n} files, {size} so far"))
                };
                self.with_progress(token, status, cancel, || commands::run(&cmd, &ctx))
            }
            _ => commands::run(&cmd, &ctx),
        };
        let mut v = match result {
            Ok(out) => out.json,
            Err(f) => {
                let hint = f.hint.map(|h| format!(" ({h})")).unwrap_or_default();
                return Err(format!("{}: {}{hint}", f.code, f.message));
            }
        };
        if let Some(key) = wrap {
            v = json!({ key: v });
        }
        if name == "scan_path" {
            // One path, so one scan.
            v = v["scans"][0].take();
        }
        if name == "system_info" {
            // Long, and no help in finding a problem.
            if let Some(cpu) = v["cpu"].as_object_mut() {
                cpu.remove("flags");
                cpu.remove("freq_mhz");
                // The average since start-up, easily taken for the present.
                cpu.remove("usage_pct");
            }
            if let Some(o) = v.as_object_mut() {
                o.remove("temps"); // same as `temperatures`
            }
        }
        Ok(v)
    }

    fn apply_cleanup(
        &self,
        args: &Map<String, Value>,
        cancel: &AtomicBool,
        quarantine: bool,
    ) -> Result<Value, String> {
        let ids: Vec<String> = args["ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        if !self.allow_prune {
            let flags: Vec<String> = ids
                .iter()
                .map(|i| format!("--id {}", crate::doctor::quote(i)))
                .collect();
            return Err(format!(
                "This server is read-only and deleted nothing. The user can run: nodewatch prune --apply {}",
                flags.join(" ")
            ));
        }
        // Plan first, confirm second: an id must have been returned by
        // plan_cleanup in this session, and the caller must confirm.
        if args.get("confirm").and_then(Value::as_bool) != Some(true) {
            return Err(
                "Nothing deleted: confirm is not true. Call plan_cleanup, show the user the plan, \
                 and only then call apply_cleanup with confirm: true."
                    .into(),
            );
        }
        {
            let mut planned = self.planned.lock().unwrap();
            if let Some(id) = ids.iter().find(|id| !planned.contains(*id)) {
                return Err(format!(
                    "Nothing deleted: {id} was not planned this session. Call plan_cleanup first."
                ));
            }
            // Consume the plan: an id may be applied once. A fresh
            // plan_cleanup is required for a second attempt.
            for id in &ids {
                planned.remove(id);
            }
        }
        // Anything can change between listing and deleting, so list again.
        let cands = prune::select(prune::candidates(cancel), &ids).map_err(|id| {
            format!("Nothing deleted: {id} is not listed any more, or never was. Call list_cleanup again.")
        })?;
        // Stop before the next item if cancelled, or if the client is gone.
        // Announced before `closing` is read: either we see that the server
        // is closing and start nothing, or it sees us and waits.
        // One deletion at a time: two apply_cleanup calls racing the same
        // candidate would both pass inspection and double-delete.
        let _deleting = Held::take(&self.deleting, 1)
            .ok_or("a deletion is already running; wait for it to finish")?;
        let _critical = crate::stop::Critical::enter();
        let ended = || {
            cancel.load(Ordering::Relaxed)
                || self.closing.load(Ordering::SeqCst)
                || crate::stop::requested()
        };
        let stop = AtomicBool::new(ended());
        let applied = std::thread::scope(|s| {
            let work = s.spawn(|| prune::apply_all(&cands, Caller::Mcp, &stop, quarantine));
            while !work.is_finished() {
                stop.store(ended(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(5));
            }
            work.join()
        });
        let applied = applied.map_err(|_| "failed while deleting; see prune.jsonl")?;
        Ok(commands::prune_applied(&applied).json)
    }

    /// Tell the client how far something is, so that it keeps waiting.
    fn with_progress<T>(
        &self,
        token: &Value,
        status: impl Fn() -> (u64, String) + Send,
        cancel: &AtomicBool,
        work: impl FnOnce() -> T,
    ) -> T {
        // Set when dropped, even by a panic.
        struct Done(AtomicBool);
        let done = Arc::new(Done(AtomicBool::new(false)));
        struct Finish(Arc<Done>);
        impl Drop for Finish {
            fn drop(&mut self) {
                self.0 .0.store(true, Ordering::Relaxed);
            }
        }
        std::thread::scope(|s| {
            let watch = done.clone();
            s.spawn(move || {
                let mut last = 0;
                loop {
                    crate::stop::sleep(PROGRESS_EVERY, &watch.0);
                    if watch.0.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let (n, message) = status();
                    if n > last {
                        last = n;
                        self.send(&json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/progress",
                            "params": {
                                "progressToken": token,
                                "progress": n,
                                "message": message,
                            },
                        }));
                    }
                }
            });
            let _finish = Finish(done);
            work()
        })
    }
}

/// One of a limited number of places; given back when dropped.
struct Held<'a>(&'a AtomicUsize);

impl<'a> Held<'a> {
    fn take(n: &'a AtomicUsize, max: usize) -> Option<Self> {
        let mut cur = n.load(Ordering::SeqCst);
        loop {
            if cur >= max {
                return None;
            }
            match n.compare_exchange_weak(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(Self(n)),
                Err(next) => cur = next,
            }
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A whole number; JSON Schema also counts 5.0 as one.
fn whole(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        let f = v.as_f64()?;
        (f.fract() == 0.0 && (0.0..1e15).contains(&f)).then_some(f as u64)
    })
}

fn is_id(v: &Value) -> bool {
    v.is_string() || v.is_i64() || v.is_u64()
}

fn all_versions() -> Vec<&'static str> {
    MODERN.iter().chain(LEGACY.iter()).copied().collect()
}

fn server_info() -> Value {
    json!({ "name": "nodewatch", "version": env!("CARGO_PKG_VERSION") })
}

fn reply(id: Option<&Value>, result: Result<Value, RpcError>) -> Value {
    let mut msg = json!({ "jsonrpc": "2.0" });
    if let Some(id) = id {
        msg["id"] = id.clone();
    }
    match result {
        Ok(r) => msg["result"] = r,
        Err(e) => {
            msg["error"] = json!({ "code": e.code, "message": e.message });
            if let Some(d) = e.data {
                msg["error"]["data"] = d;
            }
        }
    }
    msg
}

/// Check arguments against the part of JSON Schema our tools use. Clients
/// may not check, and a silently ignored typo gives a wrong answer.
fn check_args(schema: &Value, args: &Map<String, Value>) -> Result<(), String> {
    let props = schema["properties"].as_object();
    for (k, v) in args {
        let Some(p) = props.and_then(|p| p.get(k)) else {
            let known: Vec<&String> = props.into_iter().flat_map(|p| p.keys()).collect();
            return Err(match known.is_empty() {
                true => format!("Unknown argument {k}; this tool takes none"),
                false => format!("Unknown argument {k}; this tool takes {known:?}"),
            });
        };
        let ok = match p["type"].as_str() {
            Some("integer") => whole(v).is_some_and(|n| {
                let lo = p["minimum"].as_f64().is_none_or(|m| n as f64 >= m);
                let hi = p["maximum"].as_f64().is_none_or(|m| n as f64 <= m);
                lo && hi
            }),
            Some("string") => {
                v.is_string()
                    && p["enum"]
                        .as_array()
                        .is_none_or(|allowed| allowed.contains(v))
            }
            Some("array") => {
                let min = p["minItems"].as_u64().unwrap_or(0);
                let max = p["maxItems"].as_u64().unwrap_or(20);
                v.as_array().is_some_and(|a| {
                    (min as usize..=max as usize).contains(&a.len())
                        && a.iter().all(Value::is_string)
                })
            }
            Some("boolean") => v.is_boolean(),
            _ => false,
        };
        if !ok {
            return Err(format!("Bad value {v} for {k}; expected {p}"));
        }
    }
    for r in schema["required"].as_array().into_iter().flatten() {
        let r = r.as_str().unwrap_or_default();
        if !args.contains_key(r) {
            return Err(format!("Missing argument {r}"));
        }
    }
    Ok(())
}

fn tools(allow_prune: bool) -> Vec<Value> {
    let int = |min: u64, max: u64, what: &str| json!({ "type": "integer", "minimum": min, "maximum": max, "description": what });
    let text = |what: &str| json!({ "type": "string", "description": what });
    let one_of =
        |v: [&str; 2], what: &str| json!({ "type": "string", "enum": v, "description": what });
    let read = |name: &str, title: &str, what: &str, props: Value, required: &[&str]| {
        let mut schema = json!({ "type": "object", "additionalProperties": false });
        if props.as_object().is_some_and(|p| !p.is_empty()) {
            schema["properties"] = props;
        }
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        json!({
            "name": name,
            "title": title,
            "description": what,
            "inputSchema": schema,
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        })
    };
    let mut out = vec![
        read(
            "machine_report",
            "Machine report",
            "Health of this machine in one answer; call this first. Gives an overall verdict (ok, warn, crit), problems with the most urgent first, what could not be checked, every drive's free space, memory, CPU use and the busiest processes. Takes a few seconds on first run while live baselines are sampled.",
            json!({}),
            &[],
        ),
        read(
            "scan_path",
            "Find what uses space",
            "Biggest folders and files under a path, by real disk use, on that drive only. If complete is false, sizes are minimums: stopped_by and unreadable say why. To find what fills a drive, scan it, then scan its biggest folder.",
            json!({
                "path": text("Absolute path of a drive or folder"),
                "top": int(1, 50, "Folders to return (default 10)"),
                "files": int(0, 50, "Files to return (default 10)"),
                "depth": int(1, 10, "Levels of folders to list (default 1)"),
                "rank_by": one_of(["size", "files"], "Rank folders by size, or by number of files to find what uses up inodes (default size)"),
                "timeout_secs": int(1, 600, "Stop and return what was found after this long (default 45). Many clients give up after 60; scanning a subfolder is better than a longer limit"),
            }),
            &["path"],
        ),
        read(
            "top_writers",
            "Find who is writing",
            "Processes with files open for writing on a drive or folder, fastest first, and space held by deleted files that are still open. other_active_writers wrote during the sample but had no file open there: compare both lists. The write rate covers all drives together, so do not attribute it to one drive. processes_not_permitted counts processes that could not be checked without root.",
            json!({
                "path": text("Absolute path of a drive or folder (default: every drive)"),
                "sample_secs": int(1, 60, "How long to measure (default 2)"),
                "top": int(1, 50, "Processes to return (default 10)"),
            }),
            &[],
        ),
        read(
            "disk_growth",
            "Disk growth",
            "How much each drive grew since about the given time ago, and when it would be full at that rate. Compares with snapshots, which this tool and machine_report save at most once an hour: check baseline.age_secs for the real period. The first call has nothing to compare with, so baseline is null.",
            json!({ "since": text("How long ago, such as 24h, 7d or 2w (default 24h)") }),
            &[],
        ),
        read(
            "system_info",
            "System details",
            "CPU, memory, swap, load, temperatures, drives, and the top processes with their command lines. cpu_pct of 100 is one full core.",
            json!({
                "processes": int(0, 50, "Processes to return (default 10)"),
                "rank_by": one_of(["cpu", "memory"], "Rank processes by this (default cpu)"),
            }),
            &[],
        ),
        read(
            "drive_health",
            "Drive health",
            "SMART health, temperature, wear and age of each drive. status needs_root means it could not be read without root, not that the drive is fine.",
            json!({}),
            &[],
        ),
        read(
            "io_rates",
            "Drive activity",
            "How fast each drive is reading and writing, measured over one second.",
            json!({}),
            &[],
        ),
        read(
            "list_cleanup",
            "List what is safe to delete",
            "Regenerable caches and stale temporary folders that can be deleted safely, with size and consequence. Deletes nothing. bytes is null if the size is unknown. Can take a minute on a slow drive.",
            json!({}),
            &[],
        ),
        read(
            "net_status",
            "Network and services",
            "Listening sockets (from /proc/net), failed systemd units and Docker containers. pid/process are null when the socket owner cannot be attributed without root. unavailable:true means no source could be read.",
            json!({}),
            &[],
        ),
        read(
            "plan_cleanup",
            "Plan cleanup (dry-run)",
            "Dry-run: returns the exact items apply_cleanup would delete and records them for this session. Deletes nothing. Call before apply_cleanup; the user must agree to these ids first.",
            json!({ "ids": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 20 } }),
            &["ids"],
        ),
        read(
            "forecast",
            "Disk forecasts and baselines",
            "Least-squares days-until-full per drive (only when r² >= 0.85 over >= 3 snapshots spanning >= 6h), plus 7-day median and MAD baselines for load, CPU and memory. Empty forecasts mean not enough history yet — not that drives are safe.",
            json!({}),
            &[],
        ),
    ];
    if allow_prune {
        out.push(json!({
            "name": "apply_cleanup",
            "title": "Delete listed items",
            "description": "Permanently delete items planned with plan_cleanup, by id. Requires confirm: true after the user agrees to exactly these ids. Items in use are skipped, with the reason in message. If this call times out, ~/.local/state/nodewatch/prune.jsonl says what was deleted.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": 20,
                        "description": "Ids exactly as plan_cleanup returned them",
                    },
                    "confirm": {
                        "type": "boolean",
                        "description": "True only after the user agreed to exactly these ids",
                    },
                },
                "required": ["ids", "confirm"],
                "additionalProperties": false,
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false,
            },
            "_meta": { "anthropic/requiresUserInteraction": true },
        }));
        out.push(json!({
            "name": "quarantine_cleanup",
            "title": "Quarantine listed items",
            "description": "Move items planned with plan_cleanup into quarantine instead of deleting them, by id. Requires confirm: true after the user agrees to exactly these ids. Only stale /tmp entries move; other items are skipped. Restorable with restore_quarantine.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": 20,
                        "description": "Ids exactly as plan_cleanup returned them",
                    },
                    "confirm": {
                        "type": "boolean",
                        "description": "True only after the user agreed to exactly these ids",
                    },
                },
                "required": ["ids", "confirm"],
                "additionalProperties": false,
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false,
            },
            "_meta": { "anthropic/requiresUserInteraction": true },
        }));
        out.push(json!({
            "name": "restore_quarantine",
            "title": "Restore a quarantined item",
            "description": "Move a quarantined item back to its original /tmp location. Refuses if the original path exists again. Takes the quarantine name from list_quarantine.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Quarantine name from list_quarantine" },
                },
                "required": ["name"],
                "additionalProperties": false,
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false,
            },
            "_meta": { "anthropic/requiresUserInteraction": true },
        }));
    }
    out.push(json!({
        "name": "list_quarantine",
        "title": "List quarantined items",
        "description": "Quarantined items with age and size, oldest first. Takes no arguments.",
        "inputSchema": { "type": "object", "additionalProperties": false },
        "annotations": { "readOnlyHint": true, "openWorldHint": false },
    }));
    out.push(json!({
        "name": "plan_purge_quarantine",
        "title": "Plan quarantine purge (dry-run)",
        "description": "Dry-run: lists quarantined items older than older_than (default 7d) that purge_quarantine would delete. Deletes nothing.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "older_than": { "type": "string", "description": "Minimum quarantine age, such as 24h, 7d or 2w (default 7d)" },
            },
            "additionalProperties": false,
        },
        "annotations": { "readOnlyHint": true, "openWorldHint": false },
    }));
    if allow_prune {
        out.push(json!({
            "name": "purge_quarantine",
            "title": "Permanently purge quarantined items",
            "description": "Permanently delete quarantined items older than older_than (default 7d), oldest first. Requires confirm: true after the user agrees. Items in use are skipped. Takes no paths; only quarantine names. Purged items cannot be restored.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "older_than": { "type": "string", "description": "Minimum quarantine age, such as 24h, 7d or 2w (default 7d)" },
                    "confirm": {
                        "type": "boolean",
                        "description": "True only after the user agreed to exactly these items",
                    },
                },
                "required": ["confirm"],
                "additionalProperties": false,
            },
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false,
            },
            "_meta": { "anthropic/requiresUserInteraction": true },
        }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Run a whole session; the replies, each checked to be one line of JSON.
    fn session(lines: &[Value], allow_prune: bool) -> Vec<Value> {
        let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
        raw_session(input.as_bytes(), allow_prune)
    }
    fn raw_session(input: &[u8], allow_prune: bool) -> Vec<Value> {
        let sink = Sink::default();
        serve(input, sink.clone(), allow_prune);
        let bytes = sink.0.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).expect(l))
            .collect()
    }
    fn modern(id: u64, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }
    fn hello(version: &str) -> Value {
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": version, "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } } })
    }
    fn legacy(id: u64, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }
    fn by_id(replies: &[Value], id: u64) -> &Value {
        replies.iter().find(|r| r["id"] == id).expect("a reply")
    }

    fn server(allow_prune: bool) -> Arc<Server<Sink>> {
        Arc::new(Server {
            out: Arc::new(Mutex::new(Sink::default())),
            tool_defs: tools(allow_prune),
            allow_prune,
            session: Mutex::new(None),
            running: Mutex::new(HashMap::new()),
            busy: AtomicUsize::new(0),
            deleting: AtomicUsize::new(0),
            planned: Mutex::new(std::collections::HashSet::new()),
            closing: AtomicBool::new(false),
            scans: AtomicUsize::new(0),
        })
    }

    #[test]
    fn an_id_is_free_again_once_answered_or_cancelled() {
        let s = server(false);
        let call = |id: u64, name: &str, args: Value| {
            modern(id, "tools/call", json!({ "name": name, "arguments": args }))
        };
        // Answered.
        for _ in 0..50 {
            let msg = call(1, "scan_path", json!({ "path": "x" }));
            let cancel = s.register(&msg["id"], true).ok().expect("id still in use");
            assert!(s.finish_call(&msg, &cancel).is_some());
        }
        // Cancelled: free at once, and slow tools stop soon after.
        for id in 0..MAX_CALLS as u64 {
            let slow = call(id, "top_writers", json!({ "sample_secs": 10 }));
            assert!(s.start_call(slow));
        }
        assert!(s.register(&json!(99), true).is_err(), "full");
        for id in 0..MAX_CALLS as u64 {
            s.notified(&json!({
                "method": "notifications/cancelled", "params": { "requestId": id } }));
        }
        assert!(s.register(&json!(99), true).is_ok());
        let end = Instant::now() + Duration::from_secs(8);
        while s.busy.load(Ordering::Acquire) > 0 {
            assert!(Instant::now() < end, "cancelled calls keep running");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(s.out.lock().unwrap().0.lock().unwrap().is_empty());
    }

    #[test]
    fn progress_is_reported_and_then_stops() {
        let s = server(false);
        let progress = Progress::default();
        let (token, never) = (json!("t"), AtomicBool::new(false));
        let status = || (progress.entries.load(Ordering::Relaxed), String::new());
        s.with_progress(&token, status, &never, || {
            progress.entries.store(7, Ordering::Relaxed);
            std::thread::sleep(PROGRESS_EVERY + Duration::from_millis(500));
        });
        let sent = s.out.lock().unwrap().0.lock().unwrap().clone();
        let msg: Value = serde_json::from_slice(&sent).expect("exactly one message");
        assert_eq!(msg["params"]["progressToken"], "t");
        assert_eq!(msg["params"]["progress"], 7);
    }

    #[test]
    fn whole_numbers_may_have_a_point() {
        assert_eq!(whole(&json!(5.0)), Some(5));
        for bad in [json!(5.5), json!(-1), json!("5"), json!(1e30)] {
            assert_eq!(whole(&bad), None, "{bad}");
        }
    }

    #[test]
    fn modern_client_needs_no_handshake() {
        let got = session(
            &[
                modern(1, "server/discover", json!({})),
                modern(2, "tools/list", json!({})),
                modern(3, "tools/call", json!({ "name": "io_rates" })),
                modern(4, "ping", json!({})),
            ],
            false,
        );
        // Without these keys, clients silently fall back to the old style.
        for id in [1, 2] {
            let r = &by_id(&got, id)["result"];
            assert_eq!(r["resultType"], "complete");
            assert_eq!(r["cacheScope"], "public");
            assert!(r["ttlMs"].is_u64());
            let info = &r["_meta"]["io.modelcontextprotocol/serverInfo"];
            assert_eq!(info["name"], "nodewatch");
        }
        let versions = &by_id(&got, 1)["result"]["supportedVersions"];
        assert_eq!(versions[0], "2026-07-28");
        let call = &by_id(&got, 3)["result"];
        assert_eq!(call["resultType"], "complete");
        assert!(call["structuredContent"]["drives"].is_array());
        let text = call["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed, call["structuredContent"]);
        assert_eq!(
            by_id(&got, 4)["result"]["resultType"],
            "complete",
            "modern ping answers"
        );
        assert_eq!(
            by_id(&got, 4)["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "nodewatch"
        );
    }

    #[test]
    fn older_client_handshake() {
        for (asked, agreed) in [
            ("2025-11-25", "2025-11-25"),
            ("2024-11-05", "2024-11-05"),
            ("2026-07-28", "2025-11-25"),
            ("1999-01-01", "2025-11-25"),
        ] {
            let got = session(
                &[
                    hello(asked),
                    json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
                    legacy(1, "ping", json!({})),
                    legacy(2, "tools/list", json!({})),
                    legacy(3, "resources/list", json!({})),
                ],
                false,
            );
            assert_eq!(got.len(), 4, "the notification gets no reply");
            assert_eq!(got[0]["result"]["protocolVersion"], agreed);
            assert_eq!(by_id(&got, 1)["result"], json!({}));
            let list = &by_id(&got, 2)["result"];
            assert!(list.get("resultType").is_none(), "unknown to old clients");
            assert_eq!(by_id(&got, 3)["error"]["code"], METHOD_NOT_FOUND);
        }
    }

    #[test]
    fn bad_messages_get_the_right_error() {
        let mut wrong_version = modern(1, "tools/list", json!({}));
        wrong_version["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] =
            json!("1900-01-01");
        let mut no_caps = modern(2, "tools/list", json!({}));
        no_caps["params"]["_meta"]
            .as_object_mut()
            .unwrap()
            .remove("io.modelcontextprotocol/clientCapabilities");
        let got = session(
            &[
                wrong_version,
                no_caps,
                legacy(3, "tools/list", json!({})),
                modern(4, "tools/call", json!({ "name": "rm" })),
                json!([legacy(5, "ping", json!({}))]),
                json!({ "jsonrpc": "2.0", "id": null, "method": "ping" }),
            ],
            false,
        );
        let e = &by_id(&got, 1)["error"];
        assert_eq!(e["code"], UNSUPPORTED_VERSION);
        assert_eq!(e["data"]["requested"], "1900-01-01");
        assert_eq!(by_id(&got, 2)["error"]["code"], INVALID_PARAMS);
        assert_eq!(by_id(&got, 3)["error"]["code"], INVALID_PARAMS);
        assert_eq!(by_id(&got, 4)["error"]["code"], INVALID_PARAMS);
        let anonymous: Vec<_> = got.iter().filter(|r| r.get("id").is_none()).collect();
        assert_eq!(anonymous.len(), 2);
        assert!(anonymous
            .iter()
            .all(|r| r["error"]["code"] == INVALID_REQUEST));

        // Garbage does not end the session.
        let ping = legacy(9, "ping", json!({}));
        let got = raw_session(format!("{{oops\n\n\u{0}\n{ping}\n").as_bytes(), false);
        assert_eq!(got[0]["error"]["code"], PARSE_ERROR);
        assert_eq!(by_id(&got, 9)["result"], json!({}));
        let got = raw_session(b"\xff\xfe\n", false);
        assert_eq!(got[0]["error"]["code"], PARSE_ERROR);
    }

    #[test]
    fn batches_only_where_the_protocol_had_them() {
        let batch = json!([
            legacy(1, "ping", json!({})),
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            legacy(2, "tools/list", json!({})),
        ]);
        let got = session(&[hello("2025-03-26"), batch.clone()], false);
        assert_eq!(got[1].as_array().unwrap().len(), 2);
        let got = session(&[hello("2025-11-25"), batch], false);
        assert_eq!(got[1]["error"]["code"], INVALID_REQUEST);
        // More calls than may run at once are fine: they take turns.
        let args = json!({ "name": "scan_path", "arguments": { "path": "x" } });
        let many: Vec<Value> = (1..=12)
            .map(|i| legacy(i, "tools/call", args.clone()))
            .collect();
        let got = session(&[hello("2025-03-26"), Value::Array(many)], false);
        let replies = got[1].as_array().unwrap();
        assert_eq!(replies.len(), 12);
        assert!(replies.iter().all(|r| r["result"]["isError"] == true));
    }

    #[test]
    fn bad_arguments_are_explained_to_the_model() {
        for (name, args, want) in [
            ("scan_path", json!({}), "Missing argument path"),
            ("scan_path", json!({ "path": "etc" }), "absolute"),
            ("scan_path", json!({ "path": "/", "top": 0 }), "Bad value 0"),
            (
                "scan_path",
                json!({ "path": "/", "Top": 5 }),
                "Unknown argument Top",
            ),
            ("scan_path", json!({ "path": "/nope-x" }), "not_found"),
            ("system_info", json!({ "rank_by": "disk" }), "Bad value"),
            ("disk_growth", json!({ "since": "soon" }), "not a period"),
            ("io_rates", json!({ "x": 1 }), "takes none"),
        ] {
            let params = json!({ "name": name, "arguments": args });
            let got = session(&[modern(1, "tools/call", params)], false);
            let r = &got[0]["result"];
            assert_eq!(r["isError"], true, "{name} {args}");
            assert!(r.get("structuredContent").is_none());
            let text = r["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(want), "{text}");
        }
    }

    #[test]
    fn deleting_is_off_unless_the_user_turned_it_on() {
        let names = |allow| -> Vec<String> {
            tools(allow)
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert!(!names(false).contains(&"apply_cleanup".to_string()));
        assert!(names(true).contains(&"apply_cleanup".to_string()));
        for t in tools(true) {
            let reads = t["annotations"]["readOnlyHint"] == true;
            let write_tool = [
                "apply_cleanup",
                "quarantine_cleanup",
                "restore_quarantine",
                "purge_quarantine",
            ]
            .contains(&t["name"].as_str().unwrap());
            assert_eq!(reads, !write_tool, "{}", t["name"]);
            assert_eq!(t["inputSchema"]["type"], "object");
        }
        let call = |ids: Value, allow| {
            let params = json!({ "name": "apply_cleanup", "arguments": { "ids": ids } });
            let msg = modern(1, "tools/call", params);
            server(allow).answer(&msg).unwrap()["result"].clone()
        };
        let r = call(json!(["go-build-cache"]), false);
        assert_eq!(r["isError"], true);
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("read-only and deleted nothing"));
        // Paths and unknown ids delete nothing, even when it is on.
        for ids in [json!(["/etc"]), json!(["tmp:../etc"]), json!([])] {
            assert_eq!(call(ids, true)["isError"], true);
        }
    }

    #[test]
    fn a_cancelled_call_gets_no_answer() {
        let sample = json!({ "name": "top_writers", "arguments": { "sample_secs": 1 } });
        let got = session(
            &[
                modern(1, "tools/call", sample),
                json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 1 } }),
                modern(2, "tools/list", json!({})),
            ],
            false,
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["id"], 2, "answered while the other call ran");
    }

    #[test]
    fn scans_are_limited() {
        let n = AtomicUsize::new(0);
        let a = Held::take(&n, 2);
        let _b = Held::take(&n, 2);
        assert!(Held::take(&n, 2).is_none());
        drop(a);
        assert!(Held::take(&n, 2).is_some());
    }
}

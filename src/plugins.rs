//! App-wide plugin loader and event receiver.
//!
//! Plugins are sandboxed Rhai scripts loaded from `<data-dir>/plugins/*.rhai`
//! (override with `--plugins-dir <PATH>`). The worker feeds app events into
//! [`PluginBus::emit`]; each plugin script runs with the event bound as `ev`
//! (a map) and answers through registered host functions (`send_text`,
//! `send_sticker`, `kv_get`, ...). Host functions only enqueue [`PluginAction`]s;
//! the worker drains them and executes them through the normal `WorkerCmd` path,
//! so plugins never open sockets or touch `session.json` directly.
//!
//! Sandbox: no `import` / `eval`, ~100k operations and a 5 s wall-clock cap per
//! run; a plugin that errors 3 runs in a row is disabled until its file changes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime};

use rhai::{Array, Dynamic, Engine, Map, Scope};

use crate::chat::{ChatMessage, Thread};

const MAX_PLUGINS: usize = 32;
const MAX_CODE_BYTES: usize = 100_000;
const MAX_OPERATIONS: u64 = 100_000;
const TIMEOUT_SECS: u64 = 5;
const MAX_ACTIONS_PER_RUN: usize = 5;
const MAX_LOG_ENTRIES: usize = 200;
const MAX_CONSECUTIVE_ERRORS: u32 = 3;
/// Synthetic thread id used for plugin-scoped KV rows in SQLite.
const PLUGIN_KV_THREAD: &str = "__plugins__";

/// One app event delivered to every enabled plugin.
#[derive(Debug, Clone, Default)]
pub struct PluginEvent {
    /// `message` for now; more kinds can be added without breaking plugins.
    pub kind: String,
    pub thread_id: String,
    pub thread_name: String,
    pub is_group: bool,
    pub msg_id: String,
    pub sender: String,
    pub text: String,
    pub ts: i64,
    pub outgoing: bool,
}

impl PluginEvent {
    /// Build a `message` event from a live thread + message pair.
    pub fn message(thread: &Thread, msg: &ChatMessage) -> Self {
        Self {
            kind: "message".into(),
            thread_id: thread.id.clone(),
            thread_name: thread.name.clone(),
            is_group: thread.is_group,
            msg_id: msg.id.clone(),
            sender: msg.sender.clone(),
            text: msg.text.clone(),
            ts: msg.ts,
            outgoing: msg.is_outgoing,
        }
    }

    fn to_map(&self) -> Map {
        let mut m = Map::new();
        m.insert("kind".into(), Dynamic::from(self.kind.clone()));
        m.insert("thread_id".into(), Dynamic::from(self.thread_id.clone()));
        m.insert(
            "thread_name".into(),
            Dynamic::from(self.thread_name.clone()),
        );
        m.insert("is_group".into(), Dynamic::from(self.is_group));
        m.insert("msg_id".into(), Dynamic::from(self.msg_id.clone()));
        m.insert("sender".into(), Dynamic::from(self.sender.clone()));
        m.insert("text".into(), Dynamic::from(self.text.clone()));
        m.insert("ts".into(), Dynamic::from(self.ts));
        m.insert("outgoing".into(), Dynamic::from(self.outgoing));
        m
    }
}

/// One action a plugin asked the app to perform. Drained by the worker and
/// translated into `WorkerCmd`s, so all traffic still uses the standard path.
#[derive(Debug, Clone, Default)]
pub struct PluginAction {
    /// `send` (text) or `sticker`.
    pub kind: String,
    pub thread_id: String,
    pub text: String,
    pub sticker_id: u64,
    pub sticker_cate_id: u64,
    pub sticker_type: u32,
}

/// Status snapshot of one loaded plugin (for UI / REST / MCP later).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub file: String,
    pub enabled: bool,
    pub runs: u64,
    pub errors: u32,
    pub last_error: String,
}

struct LoadedPlugin {
    name: String,
    version: String,
    path: PathBuf,
    mtime: Option<SystemTime>,
    code: String,
    enabled: bool,
    runs: u64,
    errors: u32,
    last_error: String,
}

/// Parse the `# @plugin name=... version=... enabled=...` header comment.
/// Falls back to the file stem when the header is missing.
fn parse_manifest(code: &str, fallback_name: &str) -> (String, String, bool) {
    let mut name = fallback_name.to_string();
    let mut version = "0.0.0".to_string();
    let mut enabled = true;
    for line in code.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(rest) = t.strip_prefix('#').map(str::trim) {
            if let Some(meta) = rest.strip_prefix("@plugin") {
                for tok in meta.split_whitespace() {
                    if let Some((k, v)) = tok.split_once('=') {
                        let v = v.trim_matches('"');
                        match k {
                            "name" if !v.is_empty() => name = v.to_string(),
                            "version" if !v.is_empty() => version = v.to_string(),
                            "enabled" => enabled = !matches!(v, "false" | "0" | "no"),
                            _ => {}
                        }
                    }
                }
            }
        }
        break;
    }
    (name, version, enabled)
}

fn push_log(logs: &Arc<Mutex<Vec<String>>>, plugin: &str, level: &str, msg: &str) {
    if let Ok(mut l) = logs.lock() {
        let ts = crate::login::unix_now();
        l.push(format!("[{ts}] [{plugin}] {level}: {msg}"));
        let excess = l.len().saturating_sub(MAX_LOG_ENTRIES);
        if excess > 0 {
            l.drain(0..excess);
        }
    }
}

fn current_db(db: &Arc<Mutex<String>>) -> String {
    db.lock().map(|d| d.clone()).unwrap_or_default()
}

/// Build the sandboxed per-plugin engine. Host functions only touch the action
/// outbox, the log ring, and the local SQLite store through the bus db path.
fn build_engine(
    plugin_name: &str,
    db_path: Arc<Mutex<String>>,
    actions: Arc<Mutex<Vec<PluginAction>>>,
    logs: Arc<Mutex<Vec<String>>>,
) -> Engine {
    let mut engine = Engine::new();
    engine.disable_symbol("import");
    engine.disable_symbol("eval");
    engine.set_max_operations(MAX_OPERATIONS);
    let start = Instant::now();
    engine.on_progress(move |_ops| {
        if start.elapsed() > std::time::Duration::from_secs(TIMEOUT_SECS) {
            Some("plugin timeout (5s)".into())
        } else {
            None
        }
    });
    {
        let logs = logs.clone();
        let name = plugin_name.to_string();
        engine.register_fn("log", move |msg: &str| {
            push_log(&logs, &name, "info", msg);
        });
    }
    {
        let actions = actions.clone();
        engine.register_fn("send_text", move |tid: &str, text: &str| -> bool {
            let t = text.trim();
            if t.is_empty() || tid.trim().is_empty() {
                return false;
            }
            let short: String = t.chars().take(2000).collect();
            if let Ok(mut a) = actions.lock() {
                if a.len() < MAX_ACTIONS_PER_RUN {
                    a.push(PluginAction {
                        kind: "send".into(),
                        thread_id: tid.to_string(),
                        text: short,
                        ..Default::default()
                    });
                    return true;
                }
            }
            false
        });
    }
    {
        let actions = actions.clone();
        engine.register_fn(
            "send_sticker",
            move |tid: &str, sid: i64, cate: i64, stype: i64| -> bool {
                if tid.trim().is_empty() || sid < 0 || cate < 0 || stype < 0 {
                    return false;
                }
                if let Ok(mut a) = actions.lock() {
                    if a.len() < MAX_ACTIONS_PER_RUN {
                        a.push(PluginAction {
                            kind: "sticker".into(),
                            thread_id: tid.to_string(),
                            sticker_id: sid as u64,
                            sticker_cate_id: cate as u64,
                            sticker_type: stype as u32,
                            ..Default::default()
                        });
                        return true;
                    }
                }
                false
            },
        );
    }
    {
        let db = db_path.clone();
        let prefix = format!("plugin_{plugin_name}__");
        engine.register_fn("kv_get", move |key: &str| -> String {
            let dbp = current_db(&db);
            if dbp.is_empty() || key.is_empty() {
                return String::new();
            }
            crate::store::MessageStore::open(&dbp)
                .ok()
                .and_then(|s| s.thread_kv_get(PLUGIN_KV_THREAD, &format!("{prefix}{key}")))
                .unwrap_or_default()
        });
    }
    {
        let db = db_path.clone();
        let prefix = format!("plugin_{plugin_name}__");
        engine.register_fn("kv_set", move |key: &str, val: &str| -> bool {
            let dbp = current_db(&db);
            if dbp.is_empty() || key.is_empty() {
                return false;
            }
            crate::store::MessageStore::open(&dbp)
                .and_then(|mut s| {
                    s.thread_kv_set(PLUGIN_KV_THREAD, &format!("{prefix}{key}"), val)?;
                    Ok(())
                })
                .is_ok()
        });
    }
    {
        let db = db_path.clone();
        engine.register_fn("get_messages", move |tid: &str, limit: i64| -> Array {
            let lim = limit.clamp(1, 200) as usize;
            let dbp = current_db(&db);
            let mut rows: Vec<(i64, String, String, String, bool)> = Vec::new();
            if !dbp.is_empty() {
                if let Ok(store) = crate::store::MessageStore::open(&dbp) {
                    if let Ok(all) = store.messages_for_all(tid) {
                        for m in all {
                            rows.push((m.ts, m.msg_id, m.sender_name, m.text, m.is_outgoing));
                        }
                    }
                }
            }
            rows.sort_by_key(|(ts, _, _, _, _)| *ts);
            rows.into_iter()
                .rev()
                .take(lim)
                .rev()
                .map(|(ts, id, sender, text, outgoing)| {
                    let mut map = Map::new();
                    map.insert("id".into(), Dynamic::from(id));
                    map.insert("sender".into(), Dynamic::from(sender));
                    map.insert("text".into(), Dynamic::from(text));
                    map.insert("ts".into(), Dynamic::from(ts));
                    map.insert("outgoing".into(), Dynamic::from(outgoing));
                    Dynamic::from(map)
                })
                .collect()
        });
    }
    engine.register_fn("now_day", || -> String {
        chrono::Local::now().format("%Y-%m-%d").to_string()
    });
    engine
}

/// Loader + receiver: owns the plugins dir, hot-reloads changed files, and
/// dispatches events to every enabled plugin.
pub struct PluginBus {
    dir: PathBuf,
    db_path: Mutex<String>,
    plugins: Mutex<Vec<LoadedPlugin>>,
    actions: Mutex<Vec<PluginAction>>,
    logs: Mutex<Vec<String>>,
}

impl PluginBus {
    pub fn new(dir: PathBuf, db_path: String) -> Self {
        Self {
            dir,
            db_path: Mutex::new(db_path),
            plugins: Mutex::new(Vec::new()),
            actions: Mutex::new(Vec::new()),
            logs: Mutex::new(Vec::new()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Point host functions at the active account's SQLite db.
    pub fn set_db_path(&self, p: String) {
        if let Ok(mut d) = self.db_path.lock() {
            *d = p;
        }
    }

    fn scan_files(&self) -> Vec<(PathBuf, Option<SystemTime>)> {
        let mut out: Vec<(PathBuf, Option<SystemTime>)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("rhai") {
                    continue;
                }
                let mtime = entry.metadata().and_then(|m| m.modified()).ok();
                out.push((path, mtime));
            }
        }
        out.sort();
        out
    }

    fn load_file(&self, path: &Path) -> Option<LoadedPlugin> {
        let code = std::fs::read_to_string(path).ok()?;
        if code.len() > MAX_CODE_BYTES {
            return None;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("plugin")
            .to_string();
        let (name, version, enabled) = parse_manifest(&code, &stem);
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        Some(LoadedPlugin {
            name,
            version,
            path: path.to_path_buf(),
            mtime,
            code,
            enabled,
            runs: 0,
            errors: 0,
            last_error: String::new(),
        })
    }

    /// Initial load of every `*.rhai` file in the plugins dir.
    pub fn load_all(&self) {
        let mut plugins = match self.plugins.lock() {
            Ok(p) => p,
            Err(_) => return,
        };
        plugins.clear();
        for (path, _mtime) in self.scan_files() {
            if plugins.len() >= MAX_PLUGINS {
                break;
            }
            if let Some(p) = self.load_file(&path) {
                plugins.push(p);
            }
        }
    }

    /// Hot reload: drop removed files, recompile changed/new ones, keep stats
    /// for untouched plugins. Cheap enough to call on every event batch.
    pub fn reload_if_changed(&self) {
        let files = self.scan_files();
        let mut plugins = match self.plugins.lock() {
            Ok(p) => p,
            Err(_) => return,
        };
        plugins.retain(|p| files.iter().any(|(fp, _)| *fp == p.path));
        for (path, mtime) in &files {
            let existing = plugins.iter().find(|p| p.path == *path);
            let changed = match existing {
                Some(p) => p.mtime != *mtime,
                None => true,
            };
            if !changed {
                continue;
            }
            if let Some(mut p) = self.load_file(path) {
                if let Some(old) = existing {
                    p.runs = old.runs;
                    p.errors = old.errors;
                    p.last_error = old.last_error.clone();
                }
                if let Some(pos) = plugins.iter().position(|q| q.path == *path) {
                    plugins[pos] = p;
                } else if plugins.len() < MAX_PLUGINS {
                    plugins.push(p);
                }
            }
        }
    }

    /// Receiver entry point: run every enabled plugin against one event and
    /// collect the actions they enqueued.
    pub fn emit(&self, ev: &PluginEvent) {
        self.reload_if_changed();
        let ev_map = ev.to_map();
        let mut plugins = match self.plugins.lock() {
            Ok(p) => p,
            Err(_) => return,
        };
        if plugins.is_empty() {
            return;
        }
        for p in plugins.iter_mut() {
            if !p.enabled {
                continue;
            }
            let actions: Arc<Mutex<Vec<PluginAction>>> = Arc::new(Mutex::new(Vec::new()));
            let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let db = Arc::new(Mutex::new(
                self.db_path.lock().map(|d| d.clone()).unwrap_or_default(),
            ));
            let engine = build_engine(&p.name, db, actions.clone(), logs.clone());
            let ast = match engine.compile(&p.code) {
                Ok(a) => a,
                Err(e) => {
                    p.runs += 1;
                    p.errors += 1;
                    p.last_error = format!("compile: {e}");
                    push_log(&logs, &p.name, "error", &p.last_error);
                    if p.errors >= MAX_CONSECUTIVE_ERRORS {
                        p.enabled = false;
                    }
                    Self::flush_run(&logs, &actions, &self.logs, &self.actions);
                    continue;
                }
            };
            let mut scope = Scope::new();
            scope.push("ev", Dynamic::from(ev_map.clone()));
            scope.push("plugin_name", p.name.clone());
            let res = engine.eval_ast_with_scope::<Dynamic>(&mut scope, &ast);
            p.runs += 1;
            match res {
                Ok(_) => {
                    p.errors = 0;
                    p.last_error.clear();
                }
                Err(e) => {
                    p.errors += 1;
                    p.last_error = e.to_string();
                    push_log(&logs, &p.name, "error", &p.last_error);
                    if p.errors >= MAX_CONSECUTIVE_ERRORS {
                        p.enabled = false;
                    }
                }
            }
            Self::flush_run(&logs, &actions, &self.logs, &self.actions);
        }
    }

    fn flush_run(
        logs: &Arc<Mutex<Vec<String>>>,
        actions: &Arc<Mutex<Vec<PluginAction>>>,
        bus_logs: &Mutex<Vec<String>>,
        bus_actions: &Mutex<Vec<PluginAction>>,
    ) {
        if let (Ok(l), Ok(mut all)) = (logs.lock(), bus_logs.lock()) {
            all.extend(l.iter().cloned());
            let excess = all.len().saturating_sub(MAX_LOG_ENTRIES);
            if excess > 0 {
                all.drain(0..excess);
            }
        }
        if let (Ok(a), Ok(mut all)) = (actions.lock(), bus_actions.lock()) {
            all.extend(a.iter().cloned());
        }
    }

    /// Take all actions enqueued by plugins since the last drain.
    pub fn drain_actions(&self) -> Vec<PluginAction> {
        match self.actions.lock() {
            Ok(mut a) => std::mem::take(&mut *a),
            Err(_) => Vec::new(),
        }
    }

    /// Status of every loaded plugin.
    pub fn snapshot(&self) -> Vec<PluginInfo> {
        match self.plugins.lock() {
            Ok(ps) => ps
                .iter()
                .map(|p| PluginInfo {
                    name: p.name.clone(),
                    version: p.version.clone(),
                    file: p.path.display().to_string(),
                    enabled: p.enabled,
                    runs: p.runs,
                    errors: p.errors,
                    last_error: p.last_error.clone(),
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Newest-first plugin log lines.
    pub fn recent_logs(&self, n: usize) -> Vec<String> {
        match self.logs.lock() {
            Ok(l) => l.iter().rev().take(n).cloned().collect(),
            Err(_) => Vec::new(),
        }
    }
}

static BUS: OnceLock<Arc<PluginBus>> = OnceLock::new();

/// Install the global plugin bus (idempotent) and load the plugins dir.
pub fn init(dir: PathBuf, db_path: String) -> Arc<PluginBus> {
    if let Some(b) = BUS.get() {
        return b.clone();
    }
    let bus = Arc::new(PluginBus::new(dir, db_path));
    let _ = std::fs::create_dir_all(bus.dir());
    bus.load_all();
    let _ = BUS.set(bus.clone());
    bus
}

/// The global bus, if [`init`] ran.
pub fn bus() -> Option<&'static Arc<PluginBus>> {
    BUS.get()
}

/// Convenience receiver hook for one incoming/outgoing message.
pub fn emit_message(thread: &Thread, msg: &ChatMessage) {
    if let Some(b) = bus() {
        b.emit(&PluginEvent::message(thread, msg));
    }
}

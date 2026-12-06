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

pub mod abi;
mod native;
pub mod state;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime};

use native::{NativeHostState, NativePlugin};
use rhai::{Array, Dynamic, Engine, Map, Scope, AST};

use crate::chat::{ChatMessage, Thread};
pub use abi::{CtdozHostApi, CtdozPluginVTable, CTDOZ_PLUGIN_ABI_VERSION};
pub use state::{GlobalPluginState, PluginPermission};

const MAX_PLUGINS: usize = 32;
const MAX_CODE_BYTES: usize = 100_000;
const MAX_OPERATIONS: u64 = 100_000;
const TIMEOUT_SECS: u64 = 5;
const MAX_ACTIONS_PER_RUN: usize = 5;
const MAX_LOG_ENTRIES: usize = 200;
const MAX_CONSECUTIVE_ERRORS: u32 = 3;
/// Synthetic thread id used for plugin-scoped KV rows in SQLite.
pub(crate) const PLUGIN_KV_THREAD: &str = "__plugins__";

/// One app event delivered to every enabled plugin.
#[derive(Debug, Clone, Default)]
pub struct PluginEvent {
    /// Event kind (`message`, `send`, `command`, `call`, `ui_action`, `api`).
    pub kind: String,
    pub thread_id: String,
    pub thread_name: String,
    pub is_group: bool,
    pub msg_id: String,
    pub sender: String,
    pub text: String,
    pub ts: i64,
    pub outgoing: bool,
    pub is_reply: bool,
    pub command: String,
    pub args: String,
    pub call_state: String,
    pub call_id: String,
    pub peer_id: String,
    pub peer_name: String,
    pub is_video: bool,
    pub duration_secs: u64,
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
            is_reply: msg.reply_to_id.is_some(),
            ..Default::default()
        }
    }

    /// Build a `call` lifecycle event (`incoming`, `accepted`, `ended`, `missed`).
    pub fn call(
        state: &str,
        call_id: &str,
        peer_id: &str,
        peer_name: &str,
        is_video: bool,
        duration_secs: u64,
    ) -> Self {
        Self {
            kind: "call".into(),
            thread_id: peer_id.to_string(),
            thread_name: peer_name.to_string(),
            sender: peer_id.to_string(),
            call_state: state.to_string(),
            call_id: call_id.to_string(),
            peer_id: peer_id.to_string(),
            peer_name: peer_name.to_string(),
            is_video,
            duration_secs,
            ..Default::default()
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
        m.insert("is_reply".into(), Dynamic::from(self.is_reply));
        m.insert("command".into(), Dynamic::from(self.command.clone()));
        m.insert("args".into(), Dynamic::from(self.args.clone()));
        m.insert("call_state".into(), Dynamic::from(self.call_state.clone()));
        m.insert("call_id".into(), Dynamic::from(self.call_id.clone()));
        m.insert("peer_id".into(), Dynamic::from(self.peer_id.clone()));
        m.insert("peer_name".into(), Dynamic::from(self.peer_name.clone()));
        m.insert("is_video".into(), Dynamic::from(self.is_video));
        m.insert(
            "duration_secs".into(),
            Dynamic::from(self.duration_secs as i64),
        );
        m
    }

    fn to_json_string(&self) -> String {
        serde_json::json!({
            "kind": self.kind,
            "thread_id": self.thread_id,
            "thread_name": self.thread_name,
            "is_group": self.is_group,
            "msg_id": self.msg_id,
            "sender": self.sender,
            "text": self.text,
            "ts": self.ts,
            "outgoing": self.outgoing,
            "is_reply": self.is_reply,
            "command": self.command,
            "args": self.args,
            "call_state": self.call_state,
            "call_id": self.call_id,
            "peer_id": self.peer_id,
            "peer_name": self.peer_name,
            "is_video": self.is_video,
            "duration_secs": self.duration_secs,
        })
        .to_string()
    }
}

/// Result of running the `on_send` plugin pipeline on a user-initiated message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendHookResult {
    Allow(String),
    Cancel(String),
}

/// One action a plugin asked the app to perform. Drained by the worker and
/// translated into `WorkerCmd`s, so all traffic still uses the standard path.
#[derive(Debug, Clone, Default)]
pub struct PluginAction {
    /// `send`, `sticker`, `reply`, `react`, `suppress_notify`,
    /// `reject_call`, `send_busy_reply`, or `suppress_call_ring`.
    pub kind: String,
    pub thread_id: String,
    pub text: String,
    pub reply_to_msg_id: String,
    pub reaction: String,
    pub sticker_id: u64,
    pub sticker_cate_id: u64,
    pub sticker_type: u32,
}

/// Status snapshot of one loaded plugin (for UI / REST / MCP).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PluginInfo {
    pub name: String,
    pub kind: String,
    pub version: String,
    pub description: String,
    pub permissions: Vec<String>,
    pub file: String,
    pub enabled: bool,
    pub error_disabled: bool,
    pub runs: u64,
    pub errors: u32,
    pub last_error: String,
}

#[derive(Debug, Clone, Default)]
struct LifecycleHooks {
    on_load: bool,
    on_message: bool,
    on_send: bool,
    on_command: bool,
    on_call: bool,
    on_ui_action: bool,
    on_api: bool,
}

impl LifecycleHooks {
    fn from_ast(ast: &AST) -> Self {
        let mut hooks = Self::default();
        for f in ast.iter_functions() {
            match (f.name, f.params.len()) {
                ("on_load", 0) => hooks.on_load = true,
                ("on_message", 1) => hooks.on_message = true,
                ("on_send", 1) => hooks.on_send = true,
                ("on_command", 1) => hooks.on_command = true,
                ("on_call", 1) => hooks.on_call = true,
                ("on_ui_action", 1) => hooks.on_ui_action = true,
                ("on_api", 1) => hooks.on_api = true,
                _ => {}
            }
        }
        hooks
    }

    fn has_any(&self) -> bool {
        self.on_load
            || self.on_message
            || self.on_send
            || self.on_command
            || self.on_call
            || self.on_ui_action
            || self.on_api
    }

    fn handler_for_event(&self, kind: &str) -> Option<&'static str> {
        match kind {
            "message" if self.on_message => Some("on_message"),
            "send" if self.on_send => Some("on_send"),
            "command" if self.on_command => Some("on_command"),
            "call" if self.on_call => Some("on_call"),
            "ui_action" if self.on_ui_action => Some("on_ui_action"),
            "api" if self.on_api => Some("on_api"),
            _ => None,
        }
    }
}

struct LoadedPlugin {
    name: String,
    version: String,
    description: String,
    permissions: Vec<PluginPermission>,
    manifest_commands: Vec<String>,
    registered_commands: Vec<String>,
    path: PathBuf,
    mtime: Option<SystemTime>,
    ast: Option<AST>,
    compile_error: Option<String>,
    hooks: LifecycleHooks,
    loaded_hook_ran: bool,
    enabled: bool,
    error_disabled: bool,
    runs: u64,
    errors: u32,
    last_error: String,
}

struct RunTarget {
    path: PathBuf,
    name: String,
    ast: Option<AST>,
    compile_error: Option<String>,
    hooks: LifecycleHooks,
}

struct RunOutcome {
    path: PathBuf,
    ran: bool,
    ok: bool,
    error: Option<String>,
}

struct PluginManifest {
    name: String,
    version: String,
    enabled: bool,
    description: String,
    permissions: Vec<PluginPermission>,
    commands: Vec<String>,
}

fn split_manifest_tokens(meta: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let chars: Vec<char> = meta.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let key_start = i;
        while i < chars.len() && chars[i] != '=' && !chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            continue;
        }
        let key: String = chars[key_start..i].iter().collect();
        i += 1;
        let val = if i < chars.len() && chars[i] == '"' {
            i += 1;
            let mut buf = String::new();
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                }
                buf.push(chars[i]);
                i += 1;
            }
            if i < chars.len() && chars[i] == '"' {
                i += 1;
            }
            buf
        } else {
            let val_start = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            chars[val_start..i].iter().collect()
        };
        out.push((key, val));
    }
    out
}

/// Parse the `# @plugin name=... version=... enabled=... permissions=... description=...`
/// header comment. Falls back to the file stem and `messages` permission when omitted.
fn parse_manifest(code: &str, fallback_name: &str) -> PluginManifest {
    let mut name = fallback_name.to_string();
    let mut version = "0.0.0".to_string();
    let mut enabled = true;
    let mut description = String::new();
    let mut permissions: Option<Vec<PluginPermission>> = None;
    let mut commands: Vec<String> = Vec::new();

    for line in code.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(rest) = t.strip_prefix('#').map(str::trim) {
            if let Some(meta) = rest.strip_prefix("@plugin") {
                for (k, v) in split_manifest_tokens(meta) {
                    match k.as_str() {
                        "name" if !v.is_empty() => name = v,
                        "version" if !v.is_empty() => version = v,
                        "enabled" => enabled = !matches!(v.as_str(), "false" | "0" | "no"),
                        "description" => description = v,
                        "permissions" => permissions = Some(PluginPermission::parse_list(&v)),
                        "commands" => {
                            for raw in v.split(',') {
                                let norm = normalize_command(raw);
                                if !norm.is_empty()
                                    && !norm.chars().any(char::is_whitespace)
                                    && !commands.contains(&norm)
                                {
                                    commands.push(norm);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        break;
    }

    PluginManifest {
        name,
        version,
        enabled,
        description,
        permissions: permissions.unwrap_or_else(|| vec![PluginPermission::Messages]),
        commands,
    }
}

fn normalize_command(raw: &str) -> String {
    raw.trim().trim_start_matches('/').to_ascii_lowercase()
}

pub(crate) fn push_log(logs: &Arc<Mutex<Vec<String>>>, plugin: &str, level: &str, msg: &str) {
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

fn dynamic_to_json(val: Dynamic) -> serde_json::Value {
    if val.is_unit() {
        serde_json::Value::Null
    } else if let Ok(b) = val.as_bool() {
        serde_json::Value::Bool(b)
    } else if let Ok(i) = val.as_int() {
        serde_json::Value::from(i)
    } else if let Ok(f) = val.as_float() {
        serde_json::json!(f)
    } else if val.is_string() {
        serde_json::Value::String(val.into_string().unwrap_or_default())
    } else if val.is_array() {
        let arr = val.cast::<Array>();
        serde_json::Value::Array(arr.into_iter().map(dynamic_to_json).collect())
    } else if val.is_map() {
        let map = val.cast::<Map>();
        let mut obj = serde_json::Map::new();
        for (k, v) in map {
            obj.insert(k.to_string(), dynamic_to_json(v));
        }
        serde_json::Value::Object(obj)
    } else {
        serde_json::Value::String(val.to_string())
    }
}

fn build_compile_engine() -> Engine {
    let mut engine = Engine::new();
    engine.disable_symbol("import");
    engine.disable_symbol("eval");
    engine
}

/// Build the sandboxed per-plugin engine. Host functions only touch the action
/// outbox, the log ring, and the local SQLite store through the bus db path.
fn build_engine(
    plugin_name: &str,
    db_path: Arc<Mutex<String>>,
    actions: Arc<Mutex<Vec<PluginAction>>>,
    logs: Arc<Mutex<Vec<String>>>,
    commands_out: Option<Arc<Mutex<Vec<String>>>>,
) -> Engine {
    let mut engine = build_compile_engine();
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
    {
        let actions = actions.clone();
        engine.register_fn(
            "reply_text",
            move |tid: &str, msg_id: &str, text: &str| -> bool {
                let tid = tid.trim();
                let msg_id = msg_id.trim();
                let t = text.trim();
                if tid.is_empty() || msg_id.is_empty() || t.is_empty() {
                    return false;
                }
                let short: String = t.chars().take(2000).collect();
                if let Ok(mut a) = actions.lock() {
                    if a.len() < MAX_ACTIONS_PER_RUN {
                        a.push(PluginAction {
                            kind: "reply".into(),
                            thread_id: tid.to_string(),
                            reply_to_msg_id: msg_id.to_string(),
                            text: short,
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
        let actions = actions.clone();
        engine.register_fn(
            "react_msg",
            move |tid: &str, msg_id: &str, emoji: &str| -> bool {
                let tid = tid.trim();
                let msg_id = msg_id.trim();
                let emoji = emoji.trim();
                if tid.is_empty() || msg_id.is_empty() || emoji.is_empty() {
                    return false;
                }
                if let Ok(mut a) = actions.lock() {
                    if a.len() < MAX_ACTIONS_PER_RUN {
                        a.push(PluginAction {
                            kind: "react".into(),
                            thread_id: tid.to_string(),
                            reply_to_msg_id: msg_id.to_string(),
                            reaction: emoji.to_string(),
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
        let actions = actions.clone();
        engine.register_fn("suppress_notify", move || -> bool {
            if let Ok(mut a) = actions.lock() {
                if a.len() < MAX_ACTIONS_PER_RUN {
                    a.push(PluginAction {
                        kind: "suppress_notify".into(),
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
        engine.register_fn("reject_call", move |call_id: &str| -> bool {
            let call_id = call_id.trim();
            if call_id.is_empty() {
                return false;
            }
            if let Ok(mut a) = actions.lock() {
                if a.len() < MAX_ACTIONS_PER_RUN {
                    a.push(PluginAction {
                        kind: "reject_call".into(),
                        thread_id: call_id.to_string(),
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
        engine.register_fn("send_busy_reply", move |peer_id: &str, text: &str| -> bool {
            let peer_id = peer_id.trim();
            let text = text.trim();
            if peer_id.is_empty() || text.is_empty() {
                return false;
            }
            if let Ok(mut a) = actions.lock() {
                if a.len() < MAX_ACTIONS_PER_RUN {
                    a.push(PluginAction {
                        kind: "send_busy_reply".into(),
                        thread_id: peer_id.to_string(),
                        text: text.chars().take(2000).collect(),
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
        engine.register_fn("suppress_call_ring", move || -> bool {
            if let Ok(mut a) = actions.lock() {
                if a.len() < MAX_ACTIONS_PER_RUN {
                    a.push(PluginAction {
                        kind: "suppress_call_ring".into(),
                        ..Default::default()
                    });
                    return true;
                }
            }
            false
        });
    }
    engine.register_fn("register_command", move |cmd: &str| -> bool {
        let norm = normalize_command(cmd);
        if norm.is_empty() || norm.chars().any(char::is_whitespace) {
            return false;
        }
        let Some(ref out) = commands_out else {
            return false;
        };
        if let Ok(mut list) = out.lock() {
            if !list.contains(&norm) {
                list.push(norm);
            }
            return true;
        }
        false
    });
    engine
}

/// Loader + receiver: owns the plugins dir, hot-reloads changed files, and
/// dispatches events to every enabled plugin.
pub struct PluginBus {
    dir: PathBuf,
    db_path: Arc<Mutex<String>>,
    state: Mutex<GlobalPluginState>,
    plugins: Mutex<Vec<LoadedPlugin>>,
    native_plugins: Mutex<Vec<NativePlugin>>,
    native_host: Arc<NativeHostState>,
    actions: Arc<Mutex<Vec<PluginAction>>>,
    logs: Arc<Mutex<Vec<String>>>,
    commands: Mutex<HashMap<String, String>>,
}

impl PluginBus {
    fn state_dir_for(dir: &Path) -> PathBuf {
        if dir.file_name().and_then(|s| s.to_str()) == Some("plugins") {
            if let Some(parent) = dir.parent() {
                return parent.to_path_buf();
            }
        }
        dir.to_path_buf()
    }

    pub fn new(dir: PathBuf, db_path: String) -> Self {
        let state = GlobalPluginState::load(&Self::state_dir_for(&dir));
        let db_path = Arc::new(Mutex::new(db_path));
        let actions = Arc::new(Mutex::new(Vec::new()));
        let logs = Arc::new(Mutex::new(Vec::new()));
        let native_host = Arc::new(NativeHostState {
            db_path: db_path.clone(),
            actions: actions.clone(),
            logs: logs.clone(),
        });
        Self {
            dir,
            db_path,
            state: Mutex::new(state),
            plugins: Mutex::new(Vec::new()),
            native_plugins: Mutex::new(Vec::new()),
            native_host,
            actions,
            logs,
            commands: Mutex::new(HashMap::new()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn state_dir(&self) -> PathBuf {
        Self::state_dir_for(&self.dir)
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

    fn load_file(&self, path: &Path, state: &GlobalPluginState) -> Option<LoadedPlugin> {
        let code = std::fs::read_to_string(path).ok()?;
        if code.len() > MAX_CODE_BYTES {
            return None;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("plugin")
            .to_string();
        let manifest = parse_manifest(&code, &stem);
        let enabled = state.is_enabled(&manifest.name, manifest.enabled);
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        let compile_code: String = code
            .lines()
            .map(|l| {
                let t = l.trim_start();
                if t.starts_with("# @plugin") || t.starts_with("#@plugin") {
                    l.replacen('#', "//", 1)
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let compile_engine = build_compile_engine();
        let (ast, compile_error, hooks) = match compile_engine.compile(&compile_code) {
            Ok(ast) => {
                let hooks = LifecycleHooks::from_ast(&ast);
                (Some(ast), None, hooks)
            }
            Err(e) => (
                None,
                Some(format!("compile: {e}")),
                LifecycleHooks::default(),
            ),
        };
        Some(LoadedPlugin {
            name: manifest.name,
            version: manifest.version,
            description: manifest.description,
            permissions: manifest.permissions,
            manifest_commands: manifest.commands,
            registered_commands: Vec::new(),
            path: path.to_path_buf(),
            mtime,
            ast,
            compile_error,
            hooks,
            loaded_hook_ran: false,
            enabled,
            error_disabled: false,
            runs: 0,
            errors: 0,
            last_error: String::new(),
        })
    }

    fn run_on_load_hooks(&self, targets: Vec<RunTarget>) {
        if targets.is_empty() {
            return;
        }
        let db_path = self.db_path.lock().map(|d| d.clone()).unwrap_or_default();
        let mut outcomes: Vec<(PathBuf, Option<String>, Vec<String>)> =
            Vec::with_capacity(targets.len());
        for target in targets {
            let Some(ast) = target.ast else {
                continue;
            };
            let actions: Arc<Mutex<Vec<PluginAction>>> = Arc::new(Mutex::new(Vec::new()));
            let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let cmds_out: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let db = Arc::new(Mutex::new(db_path.clone()));
            let engine = build_engine(
                &target.name,
                db,
                actions.clone(),
                logs.clone(),
                Some(cmds_out.clone()),
            );
            let mut scope = Scope::new();
            scope.push("plugin_name", target.name.clone());
            let err = match engine.call_fn::<Dynamic>(&mut scope, &ast, "on_load", ()) {
                Ok(_) => None,
                Err(e) => {
                    let msg = e.to_string();
                    push_log(&logs, &target.name, "error", &msg);
                    Some(msg)
                }
            };
            Self::flush_run(&logs, &actions, &self.logs, &self.actions);
            let reg_cmds = cmds_out.lock().map(|c| c.clone()).unwrap_or_default();
            outcomes.push((target.path, err, reg_cmds));
        }

        if let Ok(mut plugins) = self.plugins.lock() {
            for (path, err, reg_cmds) in outcomes {
                if let Some(p) = plugins.iter_mut().find(|p| p.path == path) {
                    p.loaded_hook_ran = true;
                    if err.is_none() {
                        p.registered_commands = reg_cmds;
                    }
                    if let Some(msg) = err {
                        p.errors += 1;
                        p.last_error = msg;
                        if p.errors >= MAX_CONSECUTIVE_ERRORS {
                            p.error_disabled = true;
                        }
                    }
                }
            }
        }
    }

    fn rebuild_commands(&self) {
        let mut entries: Vec<(String, Vec<String>)> = Vec::new();
        if let Ok(ps) = self.plugins.lock() {
            for p in ps.iter() {
                if !p.enabled || p.error_disabled {
                    continue;
                }
                let mut cmds = p.manifest_commands.clone();
                for c in &p.registered_commands {
                    if !cmds.contains(c) {
                        cmds.push(c.clone());
                    }
                }
                if !cmds.is_empty() {
                    entries.push((p.name.clone(), cmds));
                }
            }
        }
        if let Ok(ns) = self.native_plugins.lock() {
            for n in ns.iter() {
                if !n.enabled || n.error_disabled || n.commands.is_empty() {
                    continue;
                }
                entries.push((n.name.clone(), n.commands.clone()));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let Ok(mut map) = self.commands.lock() else {
            return;
        };
        map.clear();
        for (owner, cmds) in entries {
            for cmd in cmds {
                let norm = normalize_command(&cmd);
                if norm.is_empty() || norm.chars().any(char::is_whitespace) {
                    continue;
                }
                if let Some(existing) = map.get(&norm) {
                    if existing != &owner {
                        push_log(
                            &self.logs,
                            &owner,
                            "warn",
                            &format!("command '/{norm}' already registered by '{existing}'"),
                        );
                    }
                } else {
                    map.insert(norm, owner.clone());
                }
            }
        }
    }

    /// Initial load of every `*.rhai` file and native manifest in the plugins dir.
    pub fn load_all(&self) {
        let state = self.state.lock().map(|s| s.clone()).unwrap_or_default();
        let files = self.scan_files();
        let mut on_load_targets = Vec::new();
        {
            let mut plugins = match self.plugins.lock() {
                Ok(p) => p,
                Err(_) => return,
            };
            plugins.clear();
            for (path, _mtime) in files {
                if plugins.len() >= MAX_PLUGINS {
                    break;
                }
                if let Some(p) = self.load_file(&path, &state) {
                    if p.enabled && !p.error_disabled && p.hooks.on_load && !p.loaded_hook_ran {
                        on_load_targets.push(RunTarget {
                            path: p.path.clone(),
                            name: p.name.clone(),
                            ast: p.ast.clone(),
                            compile_error: p.compile_error.clone(),
                            hooks: p.hooks.clone(),
                        });
                    }
                    plugins.push(p);
                }
            }
        }
        self.run_on_load_hooks(on_load_targets);

        let discovered = self.scan_native_manifests();
        let mut native_on_load = Vec::new();
        if let Ok(mut natives) = self.native_plugins.lock() {
            natives.clear();
            for mut np in discovered {
                if natives.len() >= MAX_PLUGINS {
                    break;
                }
                let should_enable =
                    state.is_enabled(&np.name, false) && state.is_native_opted_in(&np.name);
                if should_enable {
                    match np.ensure_loaded(&self.native_host) {
                        Ok(()) => {
                            np.enabled = true;
                            np.error_disabled = false;
                            if let Some(rt) = np.runtime() {
                                native_on_load.push((
                                    np.manifest_path.clone(),
                                    np.name.clone(),
                                    rt,
                                ));
                            }
                        }
                        Err(e) => {
                            np.enabled = false;
                            np.error_disabled = true;
                            np.errors += 1;
                            np.last_error = e.clone();
                            push_log(&self.logs, &np.name, "error", &e);
                        }
                    }
                }
                natives.push(np);
            }
        }
        self.run_native_on_load(native_on_load);
        self.rebuild_commands();
    }

    fn scan_native_manifests(&self) -> Vec<NativePlugin> {
        NativePlugin::discover(&self.dir)
    }

    fn run_native_on_load(&self, targets: Vec<(PathBuf, String, Arc<native::NativeRuntime>)>) {
        for (manifest_path, name, rt) in targets {
            let err = rt.call_on_load().err();
            if let Some(ref msg) = err {
                push_log(&self.logs, &name, "error", msg);
            }
            if let Ok(mut natives) = self.native_plugins.lock() {
                if let Some(np) = natives
                    .iter_mut()
                    .find(|n| n.manifest_path == manifest_path)
                {
                    np.loaded_hook_ran = true;
                    if let Some(msg) = err {
                        np.errors += 1;
                        np.last_error = msg;
                        if np.errors >= MAX_CONSECUTIVE_ERRORS {
                            np.error_disabled = true;
                            np.enabled = false;
                            np.unload();
                        }
                    }
                }
            }
        }
    }

    /// Reload global state and every `*.rhai` file from disk.
    pub fn reload_all(&self) {
        let fresh_state = GlobalPluginState::load(&self.state_dir());
        if let Ok(mut s) = self.state.lock() {
            *s = fresh_state;
        }
        self.load_all();
    }

    /// Persist an explicit enable/disable toggle for a loaded plugin.
    pub fn set_plugin_enabled(&self, name: &str, enabled: bool) -> Result<(), String> {
        let mut on_load_target = None;
        let mut found_rhai = false;
        {
            let mut plugins = self
                .plugins
                .lock()
                .map_err(|_| "plugins lock poisoned".to_string())?;
            if let Some(p) = plugins.iter_mut().find(|p| p.name == name) {
                found_rhai = true;
                p.enabled = enabled;
                if enabled {
                    p.error_disabled = false;
                    p.errors = 0;
                    p.last_error.clear();
                    if p.hooks.on_load && !p.loaded_hook_ran {
                        on_load_target = Some(RunTarget {
                            path: p.path.clone(),
                            name: p.name.clone(),
                            ast: p.ast.clone(),
                            compile_error: p.compile_error.clone(),
                            hooks: p.hooks.clone(),
                        });
                    }
                }
            }
        }
        if found_rhai {
            {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| "state lock poisoned".to_string())?;
                state.set_enabled(name, enabled);
                state.save(&self.state_dir())?;
            }
            if let Some(target) = on_load_target {
                self.run_on_load_hooks(vec![target]);
            }
            self.rebuild_commands();
            return Ok(());
        }

        let mut native_on_load = Vec::new();
        {
            let mut natives = self
                .native_plugins
                .lock()
                .map_err(|_| "native plugins lock poisoned".to_string())?;
            let Some(np) = natives.iter_mut().find(|p| p.name == name) else {
                return Err(format!("plugin not found: {name}"));
            };
            {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| "state lock poisoned".to_string())?;
                state.set_enabled(name, enabled);
                if enabled {
                    state.set_native_opted_in(name, true);
                }
                state.save(&self.state_dir())?;
            }
            if enabled {
                match np.ensure_loaded(&self.native_host) {
                    Ok(()) => {
                        np.enabled = true;
                        np.error_disabled = false;
                        np.errors = 0;
                        np.last_error.clear();
                        if !np.loaded_hook_ran {
                            if let Some(rt) = np.runtime() {
                                native_on_load.push((
                                    np.manifest_path.clone(),
                                    np.name.clone(),
                                    rt,
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        np.enabled = false;
                        np.error_disabled = true;
                        np.errors += 1;
                        np.last_error = e.clone();
                        push_log(&self.logs, &np.name, "error", &e);
                        return Err(e);
                    }
                }
            } else {
                np.enabled = false;
                np.unload();
            }
        }
        self.run_native_on_load(native_on_load);
        self.rebuild_commands();
        Ok(())
    }

    /// Hot reload: drop removed files, recompile changed/new ones, keep stats
    /// for untouched plugins. Cheap enough to call on every event batch.
    pub fn reload_if_changed(&self) {
        let files = self.scan_files();
        let state = self.state.lock().map(|s| s.clone()).unwrap_or_default();
        let mut on_load_targets = Vec::new();
        let mut changed_any = false;
        {
            let mut plugins = match self.plugins.lock() {
                Ok(p) => p,
                Err(_) => return,
            };
            let before_len = plugins.len();
            plugins.retain(|p| files.iter().any(|(fp, _)| *fp == p.path));
            if plugins.len() != before_len {
                changed_any = true;
            }
            for (path, mtime) in &files {
                let existing = plugins.iter().find(|p| p.path == *path);
                let changed = match existing {
                    Some(p) => p.mtime != *mtime,
                    None => true,
                };
                if !changed {
                    continue;
                }
                changed_any = true;
                if let Some(mut p) = self.load_file(path, &state) {
                    if let Some(old) = existing {
                        p.runs = old.runs;
                    }
                    if p.enabled && !p.error_disabled && p.hooks.on_load && !p.loaded_hook_ran {
                        on_load_targets.push(RunTarget {
                            path: p.path.clone(),
                            name: p.name.clone(),
                            ast: p.ast.clone(),
                            compile_error: p.compile_error.clone(),
                            hooks: p.hooks.clone(),
                        });
                    }
                    if let Some(pos) = plugins.iter().position(|q| q.path == *path) {
                        plugins[pos] = p;
                    } else if plugins.len() < MAX_PLUGINS {
                        plugins.push(p);
                    }
                }
            }
        }
        self.run_on_load_hooks(on_load_targets);

        let discovered = self.scan_native_manifests();
        let mut native_on_load = Vec::new();
        if let Ok(mut natives) = self.native_plugins.lock() {
            let before_len = natives.len();
            natives.retain(|n| {
                discovered
                    .iter()
                    .any(|d| d.manifest_path == n.manifest_path)
            });
            if natives.len() != before_len {
                changed_any = true;
            }
            for mut d in discovered {
                let existing = natives.iter().find(|n| n.manifest_path == d.manifest_path);
                if let Some(old) = existing {
                    if old.mtime == d.mtime {
                        continue;
                    }
                    d.runs = old.runs;
                }
                changed_any = true;
                let should_enable =
                    state.is_enabled(&d.name, false) && state.is_native_opted_in(&d.name);
                if should_enable {
                    match d.ensure_loaded(&self.native_host) {
                        Ok(()) => {
                            d.enabled = true;
                            d.error_disabled = false;
                            if let Some(rt) = d.runtime() {
                                native_on_load.push((d.manifest_path.clone(), d.name.clone(), rt));
                            }
                        }
                        Err(e) => {
                            d.enabled = false;
                            d.error_disabled = true;
                            d.errors += 1;
                            d.last_error = e.clone();
                            push_log(&self.logs, &d.name, "error", &e);
                        }
                    }
                }
                if let Some(pos) = natives
                    .iter()
                    .position(|n| n.manifest_path == d.manifest_path)
                {
                    natives[pos] = d;
                } else if natives.len() < MAX_PLUGINS {
                    natives.push(d);
                }
            }
        }
        self.run_native_on_load(native_on_load);
        if changed_any {
            self.rebuild_commands();
        }
    }

    /// Receiver entry point: run every enabled plugin against one event and
    /// collect the actions they enqueued.
    pub fn emit(&self, ev: &PluginEvent) {
        let _ = self.emit_with_result(ev);
    }

    /// Dispatch an event to every enabled plugin, returning structured JSON
    /// values from lifecycle hooks that return non-unit values.
    pub fn emit_with_result(&self, ev: &PluginEvent) -> Vec<(String, serde_json::Value)> {
        self.emit_with_result_internal(ev, None)
    }

    /// Dispatch an event to every enabled plugin and return only the actions
    /// enqueued during this call, leaving `self.actions` untouched.
    pub fn emit_and_collect_actions(&self, ev: &PluginEvent) -> Vec<PluginAction> {
        let mut collected = Vec::new();
        let _ = self.emit_with_result_internal(ev, Some(&mut collected));
        collected
    }

    fn emit_with_result_internal(
        &self,
        ev: &PluginEvent,
        mut scoped_actions: Option<&mut Vec<PluginAction>>,
    ) -> Vec<(String, serde_json::Value)> {
        self.reload_if_changed();
        let mut results = Vec::new();
        let ev_map = ev.to_map();
        let mut targets: Vec<RunTarget> = match self.plugins.lock() {
            Ok(ps) => ps
                .iter()
                .filter(|p| {
                    p.enabled
                        && !p.error_disabled
                        && (ev.kind != "call" || p.permissions.contains(&PluginPermission::Calls))
                })
                .map(|p| RunTarget {
                    path: p.path.clone(),
                    name: p.name.clone(),
                    ast: p.ast.clone(),
                    compile_error: p.compile_error.clone(),
                    hooks: p.hooks.clone(),
                })
                .collect(),
            Err(_) => return Vec::new(),
        };
        if !targets.is_empty() {
            targets.sort_by(|a, b| a.name.cmp(&b.name));

            let db_path = self.db_path.lock().map(|d| d.clone()).unwrap_or_default();
            let mut outcomes = Vec::with_capacity(targets.len());

            for target in targets {
                let actions: Arc<Mutex<Vec<PluginAction>>> = Arc::new(Mutex::new(Vec::new()));
                let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
                let db = Arc::new(Mutex::new(db_path.clone()));

                let Some(ast) = target.ast else {
                    let err = target
                        .compile_error
                        .unwrap_or_else(|| "compile: unknown error".to_string());
                    push_log(&logs, &target.name, "error", &err);
                    Self::flush_logs(&logs, &self.logs);
                    outcomes.push(RunOutcome {
                        path: target.path,
                        ran: true,
                        ok: false,
                        error: Some(err),
                    });
                    continue;
                };

                let handler = target.hooks.handler_for_event(&ev.kind);
                let use_legacy =
                    handler.is_none() && !target.hooks.has_any() && ev.kind == "message";
                if handler.is_none() && !use_legacy {
                    continue;
                }

                let engine = build_engine(&target.name, db, actions.clone(), logs.clone(), None);
                let mut scope = Scope::new();
                scope.push("ev", Dynamic::from(ev_map.clone()));
                scope.push("plugin_name", target.name.clone());

                let res = if let Some(fn_name) = handler {
                    engine.call_fn::<Dynamic>(
                        &mut scope,
                        &ast,
                        fn_name,
                        (Dynamic::from(ev_map.clone()),),
                    )
                } else {
                    engine.eval_ast_with_scope::<Dynamic>(&mut scope, &ast)
                };

                match res {
                    Ok(val) => {
                        if !val.is_unit() {
                            results.push((target.name.clone(), dynamic_to_json(val)));
                        }
                        outcomes.push(RunOutcome {
                            path: target.path,
                            ran: true,
                            ok: true,
                            error: None,
                        });
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        push_log(&logs, &target.name, "error", &msg);
                        outcomes.push(RunOutcome {
                            path: target.path,
                            ran: true,
                            ok: false,
                            error: Some(msg),
                        });
                    }
                }
                if let Some(out) = scoped_actions.as_deref_mut() {
                    Self::flush_logs(&logs, &self.logs);
                    if let Ok(mut a) = actions.lock() {
                        out.extend(a.drain(..));
                    }
                } else {
                    Self::flush_run(&logs, &actions, &self.logs, &self.actions);
                }
            }

            if let Ok(mut plugins) = self.plugins.lock() {
                for outcome in outcomes {
                    if !outcome.ran {
                        continue;
                    }
                    if let Some(p) = plugins.iter_mut().find(|p| p.path == outcome.path) {
                        p.runs += 1;
                        if outcome.ok {
                            p.errors = 0;
                            p.last_error.clear();
                        } else {
                            p.errors += 1;
                            p.last_error = outcome.error.unwrap_or_default();
                            if p.errors >= MAX_CONSECUTIVE_ERRORS {
                                p.error_disabled = true;
                            }
                        }
                    }
                }
            }
        }

        let mut native_targets: Vec<(String, PathBuf, Arc<native::NativeRuntime>)> =
            match self.native_plugins.lock() {
                Ok(ns) => ns
                    .iter()
                    .filter(|n| {
                        n.enabled
                            && !n.error_disabled
                            && (ev.kind != "call"
                                || n.permissions.contains(&PluginPermission::Calls))
                    })
                    .filter_map(|n| {
                        n.runtime()
                            .map(|rt| (n.name.clone(), n.manifest_path.clone(), rt))
                    })
                    .collect(),
                Err(_) => Vec::new(),
            };
        if !native_targets.is_empty() {
            native_targets.sort_by(|a, b| a.0.cmp(&b.0));
            let ev_json = ev.to_json_string();
            let mut native_outcomes = Vec::with_capacity(native_targets.len());
            let native_scoped = if scoped_actions.is_some() {
                Some(Arc::new(Mutex::new(Vec::new())))
            } else {
                None
            };
            let _scoped_guard = native_scoped
                .as_ref()
                .map(|sink| native::ScopedActionSinkGuard::new(sink.clone()));
            for (name, manifest_path, rt) in native_targets {
                match rt.call_event(&ev_json) {
                    Ok(raw) => {
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() {
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                                if !val.is_null() {
                                    results.push((name.clone(), val));
                                }
                            }
                        }
                        native_outcomes.push((manifest_path, true, None));
                    }
                    Err(e) => {
                        push_log(&self.logs, &name, "error", &e);
                        native_outcomes.push((manifest_path, false, Some(e)));
                    }
                }
            }
            if let (Some(sink), Some(out)) = (native_scoped, scoped_actions.as_deref_mut()) {
                if let Ok(mut a) = sink.lock() {
                    out.extend(a.drain(..));
                }
            }
            if let Ok(mut natives) = self.native_plugins.lock() {
                for (manifest_path, ok, err) in native_outcomes {
                    if let Some(np) = natives
                        .iter_mut()
                        .find(|n| n.manifest_path == manifest_path)
                    {
                        np.runs += 1;
                        if ok {
                            np.errors = 0;
                            np.last_error.clear();
                        } else {
                            np.errors += 1;
                            np.last_error = err.unwrap_or_default();
                            if np.errors >= MAX_CONSECUTIVE_ERRORS {
                                np.error_disabled = true;
                                np.enabled = false;
                                np.unload();
                            }
                        }
                    }
                }
            }
        }

        results
    }

    /// Run `on_send` hooks for enabled plugins with `Messages` permission in
    /// alphabetical-by-ID order. Each plugin sees the previous plugin's
    /// rewritten text; returning `action == "cancel"` short-circuits immediately.
    pub fn run_on_send(&self, thread_id: &str, text: &str, is_group: bool) -> SendHookResult {
        self.reload_if_changed();
        enum SendTarget {
            Rhai(RunTarget),
            Native(String, PathBuf, Arc<native::NativeRuntime>),
        }
        impl SendTarget {
            fn name(&self) -> &str {
                match self {
                    Self::Rhai(t) => &t.name,
                    Self::Native(name, _, _) => name,
                }
            }
        }

        let mut targets: Vec<SendTarget> = Vec::new();
        if let Ok(ps) = self.plugins.lock() {
            for p in ps.iter() {
                if p.enabled
                    && !p.error_disabled
                    && p.hooks.on_send
                    && p.permissions.contains(&PluginPermission::Messages)
                {
                    targets.push(SendTarget::Rhai(RunTarget {
                        path: p.path.clone(),
                        name: p.name.clone(),
                        ast: p.ast.clone(),
                        compile_error: p.compile_error.clone(),
                        hooks: p.hooks.clone(),
                    }));
                }
            }
        }
        if let Ok(ns) = self.native_plugins.lock() {
            for n in ns.iter() {
                if n.enabled
                    && !n.error_disabled
                    && n.permissions.contains(&PluginPermission::Messages)
                {
                    if let Some(rt) = n.runtime() {
                        targets.push(SendTarget::Native(
                            n.name.clone(),
                            n.manifest_path.clone(),
                            rt,
                        ));
                    }
                }
            }
        }
        if targets.is_empty() {
            return SendHookResult::Allow(text.to_string());
        }
        targets.sort_by(|a, b| a.name().cmp(b.name()));

        let mut current_text = text.to_string();
        let db_path = self.db_path.lock().map(|d| d.clone()).unwrap_or_default();
        let mut rhai_outcomes: Vec<RunOutcome> = Vec::new();
        let mut native_outcomes: Vec<(PathBuf, bool, Option<String>)> = Vec::new();
        let mut cancel_reason: Option<String> = None;

        for target in targets {
            let ev = PluginEvent {
                kind: "send".into(),
                thread_id: thread_id.to_string(),
                is_group,
                text: current_text.clone(),
                outgoing: true,
                ..Default::default()
            };
            let ret_val: Option<serde_json::Value> = match target {
                SendTarget::Rhai(t) => {
                    let actions: Arc<Mutex<Vec<PluginAction>>> = Arc::new(Mutex::new(Vec::new()));
                    let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
                    let db = Arc::new(Mutex::new(db_path.clone()));
                    let Some(ast) = t.ast else {
                        let err = t
                            .compile_error
                            .unwrap_or_else(|| "compile: unknown error".to_string());
                        push_log(&logs, &t.name, "error", &err);
                        Self::flush_run(&logs, &actions, &self.logs, &self.actions);
                        rhai_outcomes.push(RunOutcome {
                            path: t.path,
                            ran: true,
                            ok: false,
                            error: Some(err),
                        });
                        continue;
                    };
                    let engine =
                        build_engine(&t.name, db, actions.clone(), logs.clone(), None);
                    let ev_map = ev.to_map();
                    let mut scope = Scope::new();
                    scope.push("ev", Dynamic::from(ev_map.clone()));
                    scope.push("plugin_name", t.name.clone());
                    let out = match engine.call_fn::<Dynamic>(
                        &mut scope,
                        &ast,
                        "on_send",
                        (Dynamic::from(ev_map),),
                    ) {
                        Ok(val) => {
                            rhai_outcomes.push(RunOutcome {
                                path: t.path,
                                ran: true,
                                ok: true,
                                error: None,
                            });
                            if val.is_unit() {
                                None
                            } else {
                                Some(dynamic_to_json(val))
                            }
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            push_log(&logs, &t.name, "error", &msg);
                            rhai_outcomes.push(RunOutcome {
                                path: t.path,
                                ran: true,
                                ok: false,
                                error: Some(msg),
                            });
                            None
                        }
                    };
                    Self::flush_run(&logs, &actions, &self.logs, &self.actions);
                    out
                }
                SendTarget::Native(name, manifest_path, rt) => {
                    match rt.call_event(&ev.to_json_string()) {
                        Ok(raw) => {
                            native_outcomes.push((manifest_path, true, None));
                            let trimmed = raw.trim();
                            if trimmed.is_empty() {
                                None
                            } else {
                                serde_json::from_str::<serde_json::Value>(trimmed).ok()
                            }
                        }
                        Err(e) => {
                            push_log(&self.logs, &name, "error", &e);
                            native_outcomes.push((manifest_path, false, Some(e)));
                            None
                        }
                    }
                }
            };

            if let Some(val) = ret_val {
                match val.get("action").and_then(|v| v.as_str()).unwrap_or("") {
                    "cancel" => {
                        let reason = val
                            .get("reason")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        cancel_reason = Some(reason);
                        break;
                    }
                    "modify" => {
                        if let Some(new_text) = val.get("text").and_then(|v| v.as_str()) {
                            current_text = new_text.to_string();
                        }
                    }
                    _ => {}
                }
            }
        }

        if !rhai_outcomes.is_empty() {
            if let Ok(mut plugins) = self.plugins.lock() {
                for outcome in rhai_outcomes {
                    if !outcome.ran {
                        continue;
                    }
                    if let Some(p) = plugins.iter_mut().find(|p| p.path == outcome.path) {
                        p.runs += 1;
                        if outcome.ok {
                            p.errors = 0;
                            p.last_error.clear();
                        } else {
                            p.errors += 1;
                            p.last_error = outcome.error.unwrap_or_default();
                            if p.errors >= MAX_CONSECUTIVE_ERRORS {
                                p.error_disabled = true;
                            }
                        }
                    }
                }
            }
        }
        if !native_outcomes.is_empty() {
            if let Ok(mut natives) = self.native_plugins.lock() {
                for (manifest_path, ok, err) in native_outcomes {
                    if let Some(np) = natives
                        .iter_mut()
                        .find(|n| n.manifest_path == manifest_path)
                    {
                        np.runs += 1;
                        if ok {
                            np.errors = 0;
                            np.last_error.clear();
                        } else {
                            np.errors += 1;
                            np.last_error = err.unwrap_or_default();
                            if np.errors >= MAX_CONSECUTIVE_ERRORS {
                                np.error_disabled = true;
                                np.enabled = false;
                                np.unload();
                            }
                        }
                    }
                }
            }
        }

        if let Some(reason) = cancel_reason {
            SendHookResult::Cancel(reason)
        } else {
            SendHookResult::Allow(current_text)
        }
    }

    /// Return `true` if an enabled plugin currently owns `/cmd` (or `cmd`).
    pub fn has_command(&self, cmd: &str) -> bool {
        let norm = normalize_command(cmd);
        if norm.is_empty() {
            return false;
        }
        self.commands
            .lock()
            .map(|c| c.contains_key(&norm))
            .unwrap_or(false)
    }

    /// Dispatch a `/slash` command to the enabled plugin that registered it.
    pub fn run_command(&self, thread_id: &str, cmd: &str, args: &str, is_group: bool) {
        self.reload_if_changed();
        let norm = normalize_command(cmd);
        if norm.is_empty() {
            return;
        }
        let owner = match self.commands.lock() {
            Ok(c) => c.get(&norm).cloned(),
            Err(_) => None,
        };
        let Some(owner) = owner else {
            return;
        };

        let text = if args.trim().is_empty() {
            format!("/{norm}")
        } else {
            format!("/{norm} {}", args.trim())
        };
        let ev = PluginEvent {
            kind: "command".into(),
            thread_id: thread_id.to_string(),
            is_group,
            text,
            command: norm,
            args: args.to_string(),
            ..Default::default()
        };

        let rhai_target: Option<RunTarget> = self.plugins.lock().ok().and_then(|ps| {
            ps.iter()
                .find(|p| p.name == owner && p.enabled && !p.error_disabled && p.hooks.on_command)
                .map(|p| RunTarget {
                    path: p.path.clone(),
                    name: p.name.clone(),
                    ast: p.ast.clone(),
                    compile_error: p.compile_error.clone(),
                    hooks: p.hooks.clone(),
                })
        });
        if let Some(target) = rhai_target {
            if let Some(ast) = target.ast {
                let db_path = self.db_path.lock().map(|d| d.clone()).unwrap_or_default();
                let actions: Arc<Mutex<Vec<PluginAction>>> = Arc::new(Mutex::new(Vec::new()));
                let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
                let db = Arc::new(Mutex::new(db_path));
                let engine =
                    build_engine(&target.name, db, actions.clone(), logs.clone(), None);
                let ev_map = ev.to_map();
                let mut scope = Scope::new();
                scope.push("ev", Dynamic::from(ev_map.clone()));
                scope.push("plugin_name", target.name.clone());
                let res = engine.call_fn::<Dynamic>(
                    &mut scope,
                    &ast,
                    "on_command",
                    (Dynamic::from(ev_map),),
                );
                let err = match res {
                    Ok(_) => None,
                    Err(e) => {
                        let msg = e.to_string();
                        push_log(&logs, &target.name, "error", &msg);
                        Some(msg)
                    }
                };
                Self::flush_run(&logs, &actions, &self.logs, &self.actions);
                if let Ok(mut plugins) = self.plugins.lock() {
                    if let Some(p) = plugins.iter_mut().find(|p| p.path == target.path) {
                        p.runs += 1;
                        if let Some(msg) = err {
                            p.errors += 1;
                            p.last_error = msg;
                            if p.errors >= MAX_CONSECUTIVE_ERRORS {
                                p.error_disabled = true;
                            }
                        } else {
                            p.errors = 0;
                            p.last_error.clear();
                        }
                    }
                }
            }
            return;
        }

        let native_target = self.native_plugins.lock().ok().and_then(|ns| {
            ns.iter()
                .find(|n| n.name == owner && n.enabled && !n.error_disabled)
                .and_then(|n| n.runtime().map(|rt| (n.manifest_path.clone(), rt)))
        });
        if let Some((manifest_path, rt)) = native_target {
            let res = rt.call_event(&ev.to_json_string());
            let err = match res {
                Ok(_) => None,
                Err(e) => {
                    push_log(&self.logs, &owner, "error", &e);
                    Some(e)
                }
            };
            if let Ok(mut natives) = self.native_plugins.lock() {
                if let Some(np) = natives
                    .iter_mut()
                    .find(|n| n.manifest_path == manifest_path)
                {
                    np.runs += 1;
                    if let Some(msg) = err {
                        np.errors += 1;
                        np.last_error = msg;
                        if np.errors >= MAX_CONSECUTIVE_ERRORS {
                            np.error_disabled = true;
                            np.enabled = false;
                            np.unload();
                        }
                    } else {
                        np.errors = 0;
                        np.last_error.clear();
                    }
                }
            }
        }
    }

    fn flush_logs(logs: &Arc<Mutex<Vec<String>>>, bus_logs: &Mutex<Vec<String>>) {
        if let (Ok(l), Ok(mut all)) = (logs.lock(), bus_logs.lock()) {
            all.extend(l.iter().cloned());
            let excess = all.len().saturating_sub(MAX_LOG_ENTRIES);
            if excess > 0 {
                all.drain(0..excess);
            }
        }
    }

    fn flush_run(
        logs: &Arc<Mutex<Vec<String>>>,
        actions: &Arc<Mutex<Vec<PluginAction>>>,
        bus_logs: &Mutex<Vec<String>>,
        bus_actions: &Mutex<Vec<PluginAction>>,
    ) {
        Self::flush_logs(logs, bus_logs);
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
        let mut out = Vec::new();
        if let Ok(ps) = self.plugins.lock() {
            out.extend(ps.iter().map(|p| {
                PluginInfo {
                    name: p.name.clone(),
                    kind: "rhai".to_string(),
                    version: p.version.clone(),
                    description: p.description.clone(),
                    permissions: p
                        .permissions
                        .iter()
                        .map(|perm| perm.as_str().to_string())
                        .collect(),
                    file: p.path.display().to_string(),
                    enabled: p.enabled && !p.error_disabled,
                    error_disabled: p.error_disabled,
                    runs: p.runs,
                    errors: p.errors,
                    last_error: p.last_error.clone(),
                }
            }));
        }
        if let Ok(ns) = self.native_plugins.lock() {
            out.extend(ns.iter().map(|n| {
                PluginInfo {
                    name: n.name.clone(),
                    kind: "native".to_string(),
                    version: n.version.clone(),
                    description: n.description.clone(),
                    permissions: n
                        .permissions
                        .iter()
                        .map(|perm| perm.as_str().to_string())
                        .collect(),
                    file: n.lib_path.display().to_string(),
                    enabled: n.enabled && !n.error_disabled,
                    error_disabled: n.error_disabled,
                    runs: n.runs,
                    errors: n.errors,
                    last_error: n.last_error.clone(),
                }
            }));
        }
        out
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

/// Convenience receiver hook for VoIP call lifecycle transitions.
pub fn emit_call(
    state: &str,
    call_id: &str,
    peer_id: &str,
    peer_name: &str,
    is_video: bool,
    duration_secs: u64,
) -> Vec<PluginAction> {
    if let Some(b) = bus() {
        return b.emit_and_collect_actions(&PluginEvent::call(
            state,
            call_id,
            peer_id,
            peer_name,
            is_video,
            duration_secs,
        ));
    }
    Vec::new()
}

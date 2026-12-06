//! Local HTTP REST API, Model Context Protocol (MCP) JSON-RPC 2.0 server, and Auto-Reply rules (#35).
//!
//! Enables third-party tools, automation scripts, and AI agents (Claude Desktop, Cursor, MCP clients)
//! to query threads/messages, search local history, send or schedule messages, configure auto-reply
//! rules, and export/sync conversation data over `127.0.0.1` or `stdio`.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use crate::chat;
use crate::scheduler;
use crate::session::Session;
use crate::store::{self, MessageStore};

pub const AUTOREPLY_FILE: &str = "autoreply_rules.json";
pub const DEFAULT_API_PORT: u16 = 17890;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutoReplyRule {
    pub id: String,
    pub keyword: String,
    /// `"contains"` (default), `"exact"`, or `"prefix"`.
    #[serde(default = "default_match_mode")]
    pub match_mode: String,
    pub reply_text: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional filter: `"all"`, `"direct"`, or `"group"`.
    #[serde(default = "default_scope")]
    pub scope: String,
}

fn default_match_mode() -> String {
    "contains".into()
}

fn default_true() -> bool {
    true
}

fn default_scope() -> String {
    "all".into()
}

pub fn load_autoreply_rules() -> Vec<AutoReplyRule> {
    std::fs::read_to_string(AUTOREPLY_FILE)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<AutoReplyRule>>(&s).ok())
        .unwrap_or_default()
}

pub fn save_autoreply_rules(rules: &[AutoReplyRule]) -> Result<()> {
    let text = serde_json::to_string_pretty(rules)?;
    crate::data_dir::write_private_atomic(std::path::Path::new(AUTOREPLY_FILE), text.as_bytes())?;
    Ok(())
}

/// Match an incoming message against active auto-reply rules.
pub fn match_autoreply_rule(
    rules: &[AutoReplyRule],
    incoming_text: &str,
    is_group: bool,
) -> Option<AutoReplyRule> {
    let msg_lower = incoming_text.trim().to_lowercase();
    if msg_lower.is_empty() {
        return None;
    }
    for rule in rules {
        if !rule.enabled {
            continue;
        }
        let kw = rule.keyword.trim().to_lowercase();
        if kw.is_empty() || rule.reply_text.trim().is_empty() {
            continue;
        }
        match rule.scope.as_str() {
            "direct" if is_group => continue,
            "group" if !is_group => continue,
            _ => {}
        }
        let matched = match rule.match_mode.as_str() {
            "exact" => msg_lower == kw,
            "prefix" => msg_lower.starts_with(&kw),
            _ => msg_lower.contains(&kw),
        };
        if matched {
            return Some(rule.clone());
        }
    }
    None
}

fn resolve_db_for_uin(uin: &str, configured_db: &str) -> Option<String> {
    if !configured_db.is_empty() {
        Some(configured_db.to_string())
    } else {
        (!uin.is_empty()).then(|| store::db_path_for_account(uin))
    }
}

async fn resolve_session_context(
    session: &Arc<Mutex<Session>>,
    configured_db: &str,
) -> (String, Option<String>) {
    let uin = {
        let s = session.lock().await;
        s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default()
    };
    let db = resolve_db_for_uin(&uin, configured_db);
    (uin, db)
}

fn load_account_threads(uin: &str, db_path: &str, max_msgs: usize) -> Vec<chat::Thread> {
    let mut threads = if !uin.is_empty() {
        chat::load_threads_cache_for(uin)
    } else {
        chat::load_threads_cache()
    };
    store::load_history_into_threads(db_path, &mut threads, max_msgs);
    threads
}

/// Handle a single MCP JSON-RPC 2.0 request object and return the JSON-RPC response (`None` for notifications).
pub async fn handle_mcp_request(
    session: &Arc<Mutex<Session>>,
    req: &Value,
    db_path: &str,
) -> Option<Value> {
    handle_mcp_request_bound(session, req, db_path, &None).await
}

/// Bound variant: `bound = Some(thread_id)` locks thread-scoped tools to one thread.
pub async fn handle_mcp_request_bound(
    session: &Arc<Mutex<Session>>,
    req: &Value,
    db_path: &str,
    bound: &BoundThread,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    // JSON-RPC notifications have no `id`
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let req_id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "serverInfo": {
                    "name": "ctdozlite-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "listChanged": false }
                }
            }
        })),
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {}
        })),
        "resources/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "resources": [
                    {
                        "uri": "zalo://threads",
                        "name": "Danh sách hội thoại Zalo",
                        "mimeType": "application/json",
                        "description": "Danh sách tất cả cuộc trò chuyện cá nhân, nhóm và Cloud của tôi"
                    },
                    {
                        "uri": "zalo://scheduled",
                        "name": "Danh sách tin nhắn hẹn giờ",
                        "mimeType": "application/json",
                        "description": "Các tin nhắn đang chờ phát theo lịch hẹn"
                    },
                    {
                        "uri": "zalo://autoreply",
                        "name": "Quy tắc trả lời tự động",
                        "mimeType": "application/json",
                        "description": "Cấu hình từ khóa tự động trả lời tin nhắn"
                    }
                ]
            }
        })),
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            let content = match uri {
                "zalo://threads" => {
                    let (uin, effective_db) = resolve_session_context(session, db_path).await;
                    match effective_db {
                        Some(ref db) => {
                            let threads = load_account_threads(&uin, db, 20);
                            serde_json::to_string_pretty(&threads).unwrap_or_else(|_| "[]".into())
                        }
                        None => "[]".into(),
                    }
                }
                "zalo://scheduled" => {
                    let (_, effective_db) = resolve_session_context(session, db_path).await;
                    match effective_db {
                        Some(ref db) => {
                            let list =
                                scheduler::list_pending_scheduled(db, None).unwrap_or_default();
                            serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into())
                        }
                        None => "[]".into(),
                    }
                }
                "zalo://autoreply" => {
                    let rules = load_autoreply_rules();
                    serde_json::to_string_pretty(&rules).unwrap_or_else(|_| "[]".into())
                }
                _ => json!({ "error": format!("Unknown resource URI: {uri}") }).to_string(),
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "contents": [{
                        "uri": uri,
                        "mimeType": "application/json",
                        "text": content
                    }]
                }
            }))
        }
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    {
                        "name": "zalo_status",
                        "description": "Kiểm tra trạng thái phiên đăng nhập ctdozlite và thống kê dữ liệu cục bộ",
                        "inputSchema": {
                            "type": "object",
                            "properties": {}
                        }
                    },
                    {
                        "name": "zalo_list_threads",
                        "description": "Liệt kê danh sách hội thoại (cá nhân, nhóm, Cloud của tôi)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "limit": { "type": "integer", "description": "Số hội thoại tối đa (mặc định 50)" }
                            }
                        }
                    },
                    {
                        "name": "zalo_get_messages",
                        "description": "Đọc lịch sử tin nhắn của một hội thoại từ cơ sở dữ liệu cục bộ",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "thread_id": { "type": "string", "description": "ID hội thoại hoặc nhóm" },
                                "limit": { "type": "integer", "description": "Số tin nhắn gần nhất (mặc định 50)" }
                            },
                            "required": ["thread_id"]
                        }
                    },
                    {
                        "name": "zalo_search_messages",
                        "description": "Tìm kiếm tin nhắn theo từ khóa trên toàn bộ lịch sử lưu trữ",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "query": { "type": "string", "description": "Từ khóa cần tìm" },
                                "limit": { "type": "integer", "description": "Số kết quả tối đa (mặc định 50)" }
                            },
                            "required": ["query"]
                        }
                    },
                    {
                        "name": "zalo_send_message",
                        "description": "Gửi tin nhắn văn bản tới người dùng hoặc nhóm Zalo",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "to_id": { "type": "string", "description": "ID người nhận hoặc nhóm" },
                                "text": { "type": "string", "description": "Nội dung tin nhắn" },
                                "is_group": { "type": "boolean", "description": "true nếu gửi vào nhóm" }
                            },
                            "required": ["to_id", "text"]
                        }
                    },
                    {
                        "name": "zalo_schedule_message",
                        "description": "Hẹn giờ gửi tin nhắn vào một thời điểm trong tương lai",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "to_id": { "type": "string", "description": "ID người nhận hoặc nhóm" },
                                "thread_name": { "type": "string", "description": "Tên hiển thị của hội thoại" },
                                "text": { "type": "string", "description": "Nội dung tin nhắn" },
                                "when": { "type": "string", "description": "Thời점 phát tin: +15m, +2h, HH:MM, hoặc YYYY-MM-DD HH:MM" },
                                "is_group": { "type": "boolean", "description": "true nếu gửi vào nhóm" }
                            },
                            "required": ["to_id", "text", "when"]
                        }
                    },
                    {
                        "name": "zalo_privacy",
                        "description": "Xem hoặc bật/tắt quyền LLM đọc ảnh/file của 1 thread (mặc định TẮT)",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "action": { "type": "string", "description": "'status', 'on', hoặc 'off'" },
                                "thread_id": { "type": "string", "description": "ID hội thoại" }
                            },
                            "required": ["action", "thread_id"]
                        }
                    },
                    {
                        "name": "zalo_configure_autoreply",
                        "description": "Xem hoặc thêm quy tắc tự động trả lời tin nhắn theo từ khóa",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "action": { "type": "string", "description": "'list', 'add', hoặc 'clear'" },
                                "keyword": { "type": "string", "description": "Từ khóa kích hoạt (khi action='add')" },
                                "reply_text": { "type": "string", "description": "Nội dung tự động trả lời (khi action='add')" },
                                "match_mode": { "type": "string", "description": "'contains', 'exact', hoặc 'prefix'" }
                            },
                            "required": ["action"]
                        }
                    },
                    {
                        "name": "list_plugins",
                        "description": "Liệt kê các plugin đã nạp cùng trạng thái bật/tắt, quyền và số lần chạy",
                        "inputSchema": {
                            "type": "object",
                            "properties": {}
                        }
                    },
                    {
                        "name": "toggle_plugin",
                        "description": "Bật hoặc tắt một plugin theo ID/tên",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "plugin_id": { "type": "string", "description": "Tên/ID của plugin" },
                                "enabled": { "type": "boolean", "description": "true để bật, false để tắt" }
                            },
                            "required": ["plugin_id", "enabled"]
                        }
                    },
                    {
                        "name": "reload_plugins",
                        "description": "Nạp lại toàn bộ plugin từ thư mục plugins",
                        "inputSchema": {
                            "type": "object",
                            "properties": {}
                        }
                    },
                    {
                        "name": "plugin_logs",
                        "description": "Đọc các dòng log gần nhất của hệ thống plugin",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "limit": { "type": "integer", "description": "Số dòng log tối đa (mặc định 100)" }
                            }
                        }
                    },
                    {
                        "name": "call_plugin_route",
                        "description": "Gọi route on_api của một plugin có quyền integration",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "plugin_id": { "type": "string", "description": "Tên/ID của plugin" },
                                "route": { "type": "string", "description": "Tên route xử lý trong on_api" },
                                "body": { "type": "string", "description": "Dữ liệu chuỗi/JSON gửi vào ev.text" }
                            },
                            "required": ["plugin_id", "route"]
                        }
                    }
                ]
            }
        })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let (is_err, payload) = execute_tool_call(session, name, &args, db_path, bound).await;
            Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "isError": is_err,
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
                    }]
                }
            }))
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        })),
    }
}

/// Bound thread scope for a per-thread agent session (`--mcp --thread <id>`).
/// `None` = global mode (legacy behaviour, all threads allowed).
pub type BoundThread = Option<String>;

/// Reject a tool call that targets a thread outside the bound scope.
fn check_thread_bound(bound: &BoundThread, tool: &str, got: Option<&str>) -> Option<(bool, Value)> {
    match (bound, got) {
        (Some(want), Some(got)) if got != want => Some((
            true,
            json!({ "error": format!("wrong_thread: tool '{tool}' locked to thread '{want}'") }),
        )),
        (Some(want), None) => Some((
            true,
            json!({ "error": format!("wrong_thread: tool '{tool}' requires thread '{want}'") }),
        )),
        _ => None,
    }
}

async fn execute_tool_call(
    session: &Arc<Mutex<Session>>,
    name: &str,
    args: &Value,
    db_path: &str,
    bound: &BoundThread,
) -> (bool, Value) {
    match name {
        "zalo_status" => {
            let (logged_in, uin, display_name) = {
                let s = session.lock().await;
                let logged_in = s.login.is_some() && s.zpw_sek.is_some();
                let uin = s.login.as_ref().map(|l| l.uin.clone()).unwrap_or_default();
                let display_name = s
                    .login
                    .as_ref()
                    .map(|l| l.display_name.clone())
                    .unwrap_or_default();
                (logged_in, uin, display_name)
            };
            let effective_db = resolve_db_for_uin(&uin, db_path);
            let (thread_count, scheduled_count) = match effective_db.as_deref() {
                Some(db) => {
                    let tc = MessageStore::open(db)
                        .and_then(|st| st.all_threads())
                        .map(|v| v.len())
                        .unwrap_or(0);
                    let sc = scheduler::list_pending_scheduled(db, None)
                        .map(|v| v.len())
                        .unwrap_or(0);
                    (tc, sc)
                }
                None => (0, 0),
            };
            (
                false,
                json!({
                    "ok": true,
                    "app": "ctdozlite",
                    "version": env!("CARGO_PKG_VERSION"),
                    "logged_in": logged_in,
                    "uin": uin,
                    "display_name": display_name,
                    "threads_in_db": thread_count,
                    "pending_scheduled": scheduled_count,
                }),
            )
        }
        "zalo_list_threads" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .min(500) as usize;
            let (uin, effective_db) = resolve_session_context(session, db_path).await;
            let Some(effective_db) = effective_db else {
                return (false, json!({ "threads": [] }));
            };
            let threads = load_account_threads(&uin, &effective_db, 5);
            let items: Vec<Value> = threads
                .into_iter()
                .take(limit)
                .map(|t| {
                    json!({
                        "id": t.id,
                        "name": t.name,
                        "is_group": t.is_group,
                        "preview": t.preview,
                        "time": t.time,
                        "message_count": t.messages.len(),
                    })
                })
                .collect();
            (false, json!({ "threads": items }))
        }
        "zalo_get_messages" => {
            if let Some(reject) = check_thread_bound(bound, "zalo_get_messages", args.get("thread_id").and_then(Value::as_str)) {
                return reject;
            }
            let Some(tid) = args.get("thread_id").and_then(Value::as_str) else {
                return (true, json!({ "error": "Missing required argument: thread_id" }));
            };
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .min(500) as usize;
            let (_, effective_db) = resolve_session_context(session, db_path).await;
            let Some(effective_db) = effective_db else {
                return (false, json!({ "thread_id": tid, "messages": [] }));
            };
            match MessageStore::open(&effective_db).and_then(|st| st.messages_for(tid, limit)) {
                Ok(msgs) => (false, json!({ "thread_id": tid, "messages": msgs })),
                Err(e) => (true, json!({ "error": e.to_string() })),
            }
        }
        "zalo_search_messages" => {
            if bound.is_some() {
                return (
                    true,
                    json!({ "error": "wrong_thread: global search disabled in bound mode (run unbound --mcp)" }),
                );
            }
            let Some(q) = args.get("query").and_then(Value::as_str) else {
                return (true, json!({ "error": "Missing required argument: query" }));
            };
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .min(200) as usize;
            let (_, effective_db) = resolve_session_context(session, db_path).await;
            let Some(effective_db) = effective_db else {
                return (false, json!({ "query": q, "results": [] }));
            };
            match MessageStore::open(&effective_db).and_then(|st| st.search_messages(q, limit)) {
                Ok(hits) => (false, json!({ "query": q, "results": hits })),
                Err(e) => (true, json!({ "error": e.to_string() })),
            }
        }
        "zalo_send_message" => {
            if let Some(reject) = check_thread_bound(bound, "zalo_send_message", args.get("to_id").and_then(Value::as_str)) {
                return reject;
            }
            let Some(to_id) = args.get("to_id").and_then(Value::as_str) else {
                return (true, json!({ "error": "Missing required argument: to_id" }));
            };
            let Some(text) = args.get("text").and_then(Value::as_str) else {
                return (true, json!({ "error": "Missing required argument: text" }));
            };
            let is_group = args.get("is_group").and_then(Value::as_bool).unwrap_or(false);
            let final_text = if let Some(bus) = crate::plugins::bus().cloned() {
                let hook_tid = to_id.to_string();
                let hook_text = text.to_string();
                match tokio::task::spawn_blocking(move || {
                    bus.run_on_send(&hook_tid, &hook_text, is_group)
                })
                .await
                {
                    Ok(crate::plugins::SendHookResult::Cancel(reason)) => {
                        let err = if reason.trim().is_empty() {
                            "Tin nhắn đã bị plugin hủy".to_string()
                        } else {
                            format!("Plugin đã chặn gửi: {reason}")
                        };
                        return (true, json!({ "ok": false, "cancelled": true, "error": err }));
                    }
                    Ok(crate::plugins::SendHookResult::Allow(modified)) => modified,
                    Err(_) => text.to_string(),
                }
            } else {
                text.to_string()
            };
            let s = session.lock().await.clone();
            let res = if is_group {
                chat::send_group_message(&s, to_id, &final_text).await
            } else {
                chat::send_message(&s, to_id, &final_text).await
            };
            match res {
                Ok(resp) => (false, json!({ "ok": true, "to_id": to_id, "response": resp })),
                Err(e) => (true, json!({ "error": e.to_string() })),
            }
        }
        "zalo_schedule_message" => {
            if let Some(reject) = check_thread_bound(bound, "zalo_schedule_message", args.get("to_id").and_then(Value::as_str)) {
                return reject;
            }
            let Some(to_id) = args.get("to_id").and_then(Value::as_str) else {
                return (true, json!({ "error": "Missing required argument: to_id" }));
            };
            let Some(text) = args.get("text").and_then(Value::as_str) else {
                return (true, json!({ "error": "Missing required argument: text" }));
            };
            let Some(when) = args.get("when").and_then(Value::as_str) else {
                return (true, json!({ "error": "Missing required argument: when" }));
            };
            let thread_name = args
                .get("thread_name")
                .and_then(Value::as_str)
                .unwrap_or(to_id);
            let is_group = args.get("is_group").and_then(Value::as_bool).unwrap_or(false);
            let now_ts = crate::login::unix_now();
            let deliver_at = match when.parse::<i64>() {
                Ok(ts) if ts > now_ts => ts,
                _ => match scheduler::parse_custom_schedule_input(when, now_ts) {
                    Ok(ts) => ts,
                    Err(e) => return (true, json!({ "error": e })),
                },
            };
            let (_, effective_db) = resolve_session_context(session, db_path).await;
            let Some(effective_db) = effective_db else {
                return (true, json!({ "error": "Chưa đăng nhập phiên Zalo" }));
            };
            match scheduler::schedule_message(
                &effective_db,
                to_id,
                thread_name,
                is_group,
                text,
                deliver_at,
                now_ts,
            ) {
                Ok(item) => (false, json!({ "ok": true, "scheduled": item })),
                Err(e) => (true, json!({ "error": e.to_string() })),
            }
        }
        "zalo_privacy" => {
            let Some(tid) = args.get("thread_id").and_then(Value::as_str) else {
                return (true, json!({ "error": "Missing required argument: thread_id" }));
            };
            if let Some(reject) = check_thread_bound(bound, "zalo_privacy", Some(tid)) {
                return reject;
            }
            let action = args.get("action").and_then(Value::as_str).unwrap_or("status");
            let (_, effective_db) = resolve_session_context(session, db_path).await;
            let Some(effective_db) = effective_db else {
                return (true, json!({ "error": "Chưa đăng nhập phiên Zalo" }));
            };
            match crate::store::MessageStore::open(&effective_db) {
                Ok(mut st) => match action {
                    "on" | "off" => {
                        let val = if action == "on" { "true" } else { "false" };
                        match st.thread_kv_set(tid, crate::thread_script::PRIVACY_KEY, val) {
                            Ok(()) => {
                                let _ = st.push_script_log(tid, "privacy", "info", &format!("MCP set llm_read_attachments={val}"));
                                (false, json!({ "thread_id": tid, "llm_read_attachments": action == "on" }))
                            }
                            Err(e) => (true, json!({ "error": e.to_string() })),
                        }
                    }
                    _ => {
                        let on = crate::thread_script::privacy_allowed(&st, tid);
                        (false, json!({ "thread_id": tid, "llm_read_attachments": on }))
                    }
                },
                Err(e) => (true, json!({ "error": e.to_string() })),
            }
        }
        "zalo_configure_autoreply" => {
            // Bound sessions must not see or touch global autoreply rules:
            // rules match across ALL threads by keyword, so even `list`
            // leaks another thread's automation surface.
            if bound.is_some() {
                return (
                    true,
                    json!({ "error": "wrong_thread: autoreply is global-only (run unbound --mcp)" }),
                );
            }
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("list");
            let mut rules = load_autoreply_rules();
            match action {
                "list" => (false, json!({ "rules": rules })),
                "clear" => {
                    rules.clear();
                    let _ = save_autoreply_rules(&rules);
                    (false, json!({ "ok": true, "rules": rules }))
                }
                "add" => {
                    let kw = args
                        .get("keyword")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let reply = args
                        .get("reply_text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if kw.is_empty() || reply.is_empty() {
                        return (
                            true,
                            json!({ "error": "Cần cung cấp cả keyword và reply_text" }),
                        );
                    }
                    let mode = args
                        .get("match_mode")
                        .and_then(Value::as_str)
                        .unwrap_or("contains")
                        .to_string();
                    let rule = AutoReplyRule {
                        id: format!("rule_{}", rules.len() + 1),
                        keyword: kw.to_string(),
                        match_mode: mode,
                        reply_text: reply.to_string(),
                        enabled: true,
                        scope: "all".into(),
                    };
                    rules.push(rule);
                    if let Err(e) = save_autoreply_rules(&rules) {
                        return (true, json!({ "error": e.to_string() }));
                    }
                    (false, json!({ "ok": true, "rules": rules }))
                }
                _ => (true, json!({ "error": format!("Unsupported action: {action}") })),
            }
        }
        "list_plugins" => {
            if bound.is_some() {
                return (
                    true,
                    json!({ "error": "wrong_thread: plugin tools are global-only (run unbound --mcp)" }),
                );
            }
            let plugins = crate::plugins::bus()
                .map(|b| b.snapshot())
                .unwrap_or_default();
            (false, json!({ "ok": true, "plugins": plugins }))
        }
        "toggle_plugin" => {
            if bound.is_some() {
                return (
                    true,
                    json!({ "error": "wrong_thread: plugin tools are global-only (run unbound --mcp)" }),
                );
            }
            let Some(plugin_id) = args
                .get("plugin_id")
                .or_else(|| args.get("id"))
                .and_then(Value::as_str)
            else {
                return (true, json!({ "error": "Missing required argument: plugin_id" }));
            };
            let Some(enabled) = args.get("enabled").and_then(Value::as_bool) else {
                return (true, json!({ "error": "Missing required boolean argument: enabled" }));
            };
            let Some(bus) = crate::plugins::bus().cloned() else {
                return (true, json!({ "error": "Plugin system not initialized" }));
            };
            let pid = plugin_id.to_string();
            match tokio::task::spawn_blocking(move || bus.set_plugin_enabled(&pid, enabled)).await {
                Ok(Ok(())) => (false, json!({ "ok": true, "id": plugin_id, "enabled": enabled })),
                Ok(Err(e)) => (true, json!({ "error": e })),
                Err(e) => (true, json!({ "error": format!("Plugin task failed: {e}") })),
            }
        }
        "reload_plugins" => {
            if bound.is_some() {
                return (
                    true,
                    json!({ "error": "wrong_thread: plugin tools are global-only (run unbound --mcp)" }),
                );
            }
            let Some(bus) = crate::plugins::bus().cloned() else {
                return (true, json!({ "error": "Plugin system not initialized" }));
            };
            match tokio::task::spawn_blocking(move || {
                bus.reload_all();
                bus.snapshot()
            })
            .await
            {
                Ok(plugins) => (false, json!({ "ok": true, "plugins": plugins })),
                Err(e) => (true, json!({ "error": format!("Plugin reload failed: {e}") })),
            }
        }
        "plugin_logs" => {
            if bound.is_some() {
                return (
                    true,
                    json!({ "error": "wrong_thread: plugin tools are global-only (run unbound --mcp)" }),
                );
            }
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(100)
                .min(500) as usize;
            let logs = crate::plugins::bus()
                .map(|b| b.recent_logs(limit))
                .unwrap_or_default();
            (false, json!({ "ok": true, "logs": logs }))
        }
        "call_plugin_route" => {
            if bound.is_some() {
                return (
                    true,
                    json!({ "error": "wrong_thread: plugin tools are global-only (run unbound --mcp)" }),
                );
            }
            let Some(plugin_id) = args.get("plugin_id").and_then(Value::as_str) else {
                return (true, json!({ "error": "Missing required argument: plugin_id" }));
            };
            let Some(route) = args.get("route").and_then(Value::as_str) else {
                return (true, json!({ "error": "Missing required argument: route" }));
            };
            let body = args.get("body").and_then(Value::as_str).unwrap_or("");
            let Some(bus) = crate::plugins::bus().cloned() else {
                return (true, json!({ "error": "Plugin system not initialized" }));
            };
            let pid = plugin_id.to_string();
            let rt = route.to_string();
            let body_owned = body.to_string();
            match tokio::task::spawn_blocking(move || bus.call_api_route(&pid, &rt, &body_owned))
                .await
            {
                Ok(Ok((status, resp_body))) => {
                    let data = serde_json::from_str::<Value>(&resp_body)
                        .unwrap_or_else(|_| Value::String(resp_body.clone()));
                    (
                        status >= 400,
                        json!({
                            "ok": status < 400,
                            "plugin_id": plugin_id,
                            "route": route,
                            "status": status,
                            "data": data,
                            "body": resp_body
                        }),
                    )
                }
                Ok(Err(e)) => (true, json!({ "error": e })),
                Err(e) => (true, json!({ "error": format!("Plugin route task failed: {e}") })),
            }
        }
        _ => (true, json!({ "error": format!("Unknown tool: {name}") })),
    }
}

/// Run the MCP JSON-RPC 2.0 server over `stdin`/`stdout` (`ctdozlite --mcp`).
pub async fn run_mcp_stdio_server(session: Arc<Mutex<Session>>, db_path: &str) -> Result<()> {
    run_mcp_stdio_server_bound(session, db_path, None).await
}

/// Bound variant: `--mcp --thread <id>` locks thread-scoped tools to one thread.
pub async fn run_mcp_stdio_server_bound(
    session: Arc<Mutex<Session>>,
    db_path: &str,
    bound: BoundThread,
) -> Result<()> {
    use std::io::{BufRead, Write};
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    if let Some(ref tid) = bound {
        eprintln!("🔒 MCP bound to thread: {tid}");
    }

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(trimmed) {
            Ok(req) => handle_mcp_request_bound(&session, &req, db_path, &bound).await,
            Err(e) => Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": -32700,
                    "message": format!("Parse error: {e}")
                }
            })),
        };
        if let Some(r) = resp {
            let mut out = serde_json::to_string(&r)?;
            out.push('\n');
            stdout.write_all(out.as_bytes())?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Handle a REST API request and return `(status_code, json_body)`.
pub async fn handle_rest_request(
    session: &Arc<Mutex<Session>>,
    method: &str,
    path_and_query: &str,
    body: &str,
    db_path: &str,
) -> (u16, Value) {
    let (path, query_str) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query, ""));
    let query_params: HashMap<String, String> = query_str
        .split('&')
        .filter(|s| !s.is_empty())
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((url_decode(k), url_decode(v)))
        })
        .collect();

    match (method, path) {
        ("GET", "/api/v1/status") | ("GET", "/health") => {
            let (_, val) = execute_tool_call(session, "zalo_status", &json!({}), db_path, &None).await;
            (200, val)
        }
        ("GET", "/api/v1/threads") => {
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(100);
            let (_, val) = execute_tool_call(
                session,
                "zalo_list_threads",
                &json!({ "limit": limit }),
                db_path,
                &None,
            )
            .await;
            (200, val)
        }
        ("GET", p) if p.starts_with("/api/v1/threads/") && p.ends_with("/messages") => {
            let tid = p
                .trim_start_matches("/api/v1/threads/")
                .trim_end_matches("/messages")
                .trim_matches('/');
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(100);
            let (err, val) = execute_tool_call(
                session,
                "zalo_get_messages",
                &json!({ "thread_id": tid, "limit": limit }),
                db_path,
                &None,
            )
            .await;
            (if err { 400 } else { 200 }, val)
        }
        ("GET", "/api/v1/search") => {
            let q = query_params.get("q").cloned().unwrap_or_default();
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(50);
            let (err, val) = execute_tool_call(
                session,
                "zalo_search_messages",
                &json!({ "query": q, "limit": limit }),
                db_path,
                &None,
            )
            .await;
            (if err { 400 } else { 200 }, val)
        }
        ("POST", "/api/v1/messages/send") => {
            let payload: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
            let (err, val) =
                execute_tool_call(session, "zalo_send_message", &payload, db_path, &None).await;
            (if err { 400 } else { 200 }, val)
        }
        ("POST", "/api/v1/messages/schedule") => {
            let payload: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
            let mut normalized = payload.clone();
            if normalized.get("when").is_none() {
                if let Some(ts) = normalized.get("deliver_at") {
                    normalized["when"] = json!(ts.to_string());
                }
            }
            let (err, val) =
                execute_tool_call(session, "zalo_schedule_message", &normalized, db_path, &None).await;
            (if err { 400 } else { 200 }, val)
        }
        ("GET", "/api/v1/scheduled") => {
            let tid = query_params.get("thread_id").map(String::as_str);
            let (_, effective_db) = resolve_session_context(session, db_path).await;
            let Some(effective_db) = effective_db else {
                return (200, json!({ "ok": true, "scheduled": [] }));
            };
            match scheduler::list_pending_scheduled(&effective_db, tid) {
                Ok(list) => (200, json!({ "ok": true, "scheduled": list })),
                Err(e) => (500, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("DELETE", p) if p.starts_with("/api/v1/scheduled/") => {
            let id_str = p.trim_start_matches("/api/v1/scheduled/").trim();
            let Ok(id) = id_str.parse::<i64>() else {
                return (400, json!({ "ok": false, "error": "Invalid scheduled id" }));
            };
            let (_, effective_db) = resolve_session_context(session, db_path).await;
            let Some(effective_db) = effective_db else {
                return (400, json!({ "ok": false, "error": "Chưa đăng nhập phiên Zalo" }));
            };
            match scheduler::cancel_scheduled_message(&effective_db, id) {
                Ok(cancelled) => (200, json!({ "ok": true, "cancelled": cancelled })),
                Err(e) => (500, json!({ "ok": false, "error": e.to_string() })),
            }
        }
        ("GET", "/api/v1/autoreply") => (200, json!({ "ok": true, "rules": load_autoreply_rules() })),
        ("POST", "/api/v1/autoreply") => {
            let payload: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
            if let Some(arr) = payload.get("rules").and_then(Value::as_array) {
                let rules: Vec<AutoReplyRule> = arr
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
                match save_autoreply_rules(&rules) {
                    Ok(()) => (200, json!({ "ok": true, "rules": rules })),
                    Err(e) => (500, json!({ "ok": false, "error": e.to_string() })),
                }
            } else {
                let (err, val) =
                    execute_tool_call(session, "zalo_configure_autoreply", &payload, db_path, &None).await;
                (if err { 400 } else { 200 }, val)
            }
        }
        ("GET", "/api/v1/export") => {
            let (uin, effective_db) = resolve_session_context(session, db_path).await;
            let (threads, scheduled) = match effective_db {
                Some(ref db) => (
                    load_account_threads(&uin, db, 1000),
                    scheduler::list_pending_scheduled(db, None).unwrap_or_default(),
                ),
                None => (Vec::new(), Vec::new()),
            };
            let autoreply = load_autoreply_rules();
            (
                200,
                json!({
                    "ok": true,
                    "exported_at": crate::login::unix_now(),
                    "version": env!("CARGO_PKG_VERSION"),
                    "threads": threads,
                    "scheduled_messages": scheduled,
                    "autoreply_rules": autoreply,
                }),
            )
        }
        ("GET", "/api/v1/plugins") => {
            let plugins = crate::plugins::bus()
                .map(|b| b.snapshot())
                .unwrap_or_default();
            (200, json!({ "ok": true, "plugins": plugins }))
        }
        ("POST", p) if p.starts_with("/api/v1/plugins/") && p.ends_with("/toggle") => {
            let raw_id = p
                .trim_start_matches("/api/v1/plugins/")
                .trim_end_matches("/toggle")
                .trim_matches('/');
            let plugin_id = url_decode(raw_id);
            if plugin_id.is_empty() {
                return (400, json!({ "ok": false, "error": "Missing plugin id" }));
            }
            let payload: Value = serde_json::from_str(body).unwrap_or_else(|_| json!({}));
            let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) else {
                return (
                    400,
                    json!({ "ok": false, "error": "Missing boolean field: enabled" }),
                );
            };
            let Some(bus) = crate::plugins::bus().cloned() else {
                return (
                    503,
                    json!({ "ok": false, "error": "Plugin system not initialized" }),
                );
            };
            let pid = plugin_id.clone();
            match tokio::task::spawn_blocking(move || bus.set_plugin_enabled(&pid, enabled)).await {
                Ok(Ok(())) => (
                    200,
                    json!({ "ok": true, "id": plugin_id, "enabled": enabled }),
                ),
                Ok(Err(e)) => {
                    let code = if e.contains("not found") { 404 } else { 400 };
                    (code, json!({ "ok": false, "error": e }))
                }
                Err(e) => (
                    500,
                    json!({ "ok": false, "error": format!("Plugin task failed: {e}") }),
                ),
            }
        }
        ("POST", "/api/v1/plugins/reload") => {
            let Some(bus) = crate::plugins::bus().cloned() else {
                return (
                    503,
                    json!({ "ok": false, "error": "Plugin system not initialized" }),
                );
            };
            match tokio::task::spawn_blocking(move || {
                bus.reload_all();
                bus.snapshot()
            })
            .await
            {
                Ok(plugins) => (200, json!({ "ok": true, "plugins": plugins })),
                Err(e) => (
                    500,
                    json!({ "ok": false, "error": format!("Plugin reload failed: {e}") }),
                ),
            }
        }
        ("GET", "/api/v1/plugins/logs") => {
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(100)
                .min(500);
            let logs = crate::plugins::bus()
                .map(|b| b.recent_logs(limit))
                .unwrap_or_default();
            (200, json!({ "ok": true, "logs": logs }))
        }
        ("POST", p) if p.starts_with("/api/v1/plugins/ext/") => {
            let rest = p.trim_start_matches("/api/v1/plugins/ext/");
            let Some((raw_id, raw_route)) = rest.split_once('/') else {
                return (
                    400,
                    json!({ "ok": false, "error": "Expected /api/v1/plugins/ext/{plugin_id}/{route}" }),
                );
            };
            let plugin_id = url_decode(raw_id.trim_matches('/'));
            let route = url_decode(raw_route.trim_matches('/'));
            if plugin_id.is_empty() || route.is_empty() {
                return (
                    400,
                    json!({ "ok": false, "error": "Missing plugin_id or route" }),
                );
            }
            let Some(bus) = crate::plugins::bus().cloned() else {
                return (
                    503,
                    json!({ "ok": false, "error": "Plugin system not initialized" }),
                );
            };
            let pid = plugin_id.clone();
            let rt = route.clone();
            let body_owned = body.to_string();
            match tokio::task::spawn_blocking(move || bus.call_api_route(&pid, &rt, &body_owned))
                .await
            {
                Ok(Ok((status, resp_body))) => {
                    let data = serde_json::from_str::<Value>(&resp_body)
                        .unwrap_or_else(|_| Value::String(resp_body.clone()));
                    (
                        status,
                        json!({
                            "ok": status < 400,
                            "plugin_id": plugin_id,
                            "route": route,
                            "status": status,
                            "data": data,
                            "body": resp_body
                        }),
                    )
                }
                Ok(Err(e)) => {
                    let code = if e.contains("not found") {
                        404
                    } else if e.contains("permission") {
                        403
                    } else {
                        400
                    };
                    (code, json!({ "ok": false, "error": e }))
                }
                Err(e) => (
                    500,
                    json!({ "ok": false, "error": format!("Plugin route task failed: {e}") }),
                ),
            }
        }
        ("POST", "/api/v1/mcp") => match serde_json::from_str::<Value>(body) {
            Ok(req) => match handle_mcp_request(session, &req, db_path).await {
                Some(resp) => (200, resp),
                None => (202, json!({ "ok": true })),
            },
            Err(e) => (
                400,
                json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Invalid JSON: {e}") }
                }),
            ),
        },
        _ => (
            404,
            json!({
                "ok": false,
                "error": format!("Endpoint not found: {method} {path}"),
                "available_endpoints": [
                    "GET /api/v1/status",
                    "GET /api/v1/threads",
                    "GET /api/v1/threads/{id}/messages",
                    "GET /api/v1/search?q=<keyword>",
                    "POST /api/v1/messages/send",
                    "POST /api/v1/messages/schedule",
                    "GET /api/v1/scheduled",
                    "DELETE /api/v1/scheduled/{id}",
                    "GET /api/v1/autoreply",
                    "POST /api/v1/autoreply",
                    "GET /api/v1/export",
                    "GET /api/v1/plugins",
                    "POST /api/v1/plugins/{id}/toggle",
                    "POST /api/v1/plugins/reload",
                    "GET /api/v1/plugins/logs",
                    "POST /api/v1/plugins/ext/{plugin_id}/{route}",
                    "POST /api/v1/mcp"
                ]
            }),
        ),
    }
}

/// Spawn the local HTTP REST & MCP server on `127.0.0.1:<port>`.
pub async fn run_local_http_server(
    session: Arc<Mutex<Session>>,
    port: u16,
    db_path: String,
) -> Result<()> {
    let expected_token = std::env::var("CTDOZLITE_API_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("Cần đặt CTDOZLITE_API_TOKEN để bật REST/MCP HTTP"))?;
    let bind_addr = format!("127.0.0.1:{port}");
    let listener = TcpListener::bind(&bind_addr).await?;

    loop {
        let (mut stream, _) = listener.accept().await?;
        let sess = session.clone();
        let db = db_path.clone();
        let tok = expected_token.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            let Ok(n) = stream.read(&mut buf).await else {
                return;
            };
            if n == 0 {
                return;
            }
            let raw = String::from_utf8_lossy(&buf[..n]);
            let (head, body_part) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
            let mut lines = head.lines();
            let req_line = lines.next().unwrap_or("");
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("GET");
            let path = parts.next().unwrap_or("/");

            let authorized = head.lines().any(|line| {
                line.split_once(':').is_some_and(|(name, value)| {
                    name.eq_ignore_ascii_case("authorization")
                        && value.trim().strip_prefix("Bearer ") == Some(tok.as_str())
                })
            });
            if !authorized {
                let body_str = json!({ "ok": false, "error": "Unauthorized: invalid or missing Bearer token" }).to_string();
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
                    body_str.len(),
                    body_str
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                return;
            }

            let (status, json_val) =
                handle_rest_request(&sess, method, path, body_part, &db).await;
            let status_text = format_http_status_line(status);
            let body_str = serde_json::to_string(&json_val).unwrap_or_else(|_| "{}".into());
            let resp = format!(
                "HTTP/1.1 {status_text}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_str.len(),
                body_str
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });
    }
}

/// Format an HTTP/1.1 status code and reason phrase for `100..=599`, falling back to `500 Internal Server Error`.
pub fn format_http_status_line(status: u16) -> String {
    if (100..=599).contains(&status) {
        if let Ok(code) = reqwest::StatusCode::from_u16(status) {
            let reason = code
                .canonical_reason()
                .unwrap_or(if status < 400 { "OK" } else { "Error" });
            return format!("{status} {reason}");
        }
    }
    "500 Internal Server Error".to_string()
}

fn url_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let raw = s.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'+' {
            bytes.push(b' ');
            i += 1;
        } else if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(hex) = std::str::from_utf8(&raw[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    bytes.push(val);
                    i += 3;
                    continue;
                }
            }
            bytes.push(raw[i]);
            i += 1;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

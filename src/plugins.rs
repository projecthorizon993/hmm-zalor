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
    pub action_id: String,
    pub route: String,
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
        m.insert("action_id".into(), Dynamic::from(self.action_id.clone()));
        m.insert("route".into(), Dynamic::from(self.route.clone()));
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
            "action_id": self.action_id,
            "route": self.route,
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

/// Declarative badge contributed by a `ui`-permitted plugin onto a thread row or message bubble.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PluginBadge {
    pub plugin_name: String,
    /// `"thread"` or `"message"`.
    pub target: String,
    /// Specific thread_id/msg_id, or `"*"` / `""` for all.
    pub target_id: String,
    pub text: String,
    /// Optional hex color (e.g. `"#2563EB"`).
    pub color: String,
}

/// Declarative quick-action button contributed by a `ui`-permitted plugin to the composer toolbar.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PluginQuickAction {
    pub plugin_name: String,
    pub id: String,
    pub label: String,
    pub tooltip: String,
}

/// Top-of-chat banner contributed by a `ui`-permitted plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PluginBanner {
    pub plugin_name: String,
    pub id: String,
    pub text: String,
    /// `"info"`, `"warn"`, `"error"`, or `"success"`.
    pub level: String,
}

/// One configurable field declared in a plugin's settings schema.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PluginSettingField {
    pub key: String,
    pub label: String,
    /// `"text"`, `"bool"`, `"number"`, or `"select"`.
    pub kind: String,
    pub default_value: String,
    pub options: Vec<String>,
}

/// Declarative settings form schema for one plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PluginSettingsSchema {
    pub plugin_name: String,
    pub fields: Vec<PluginSettingField>,
}

/// Optional accent/primary color override contributed by a `ui`-permitted plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PluginThemeOverride {
    pub plugin_name: String,
    pub primary_hex: String,
    pub accent_hex: String,
}

/// Snapshot of all active declarative UI contributions across enabled `ui`-permitted plugins.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PluginUiSnapshot {
    pub badges: Vec<PluginBadge>,
    pub quick_actions: Vec<PluginQuickAction>,
    pub banners: Vec<PluginBanner>,
    pub settings_schemas: Vec<PluginSettingsSchema>,
    pub theme_override: Option<PluginThemeOverride>,
}

/// One sticker item contributed by a `stickers`-permitted plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PluginStickerItem {
    pub id: String,
    pub sticker_id: Option<u64>,
    pub cate_id: Option<u64>,
    pub sticker_type: u32,
    pub thumb_url: String,
    pub media_url: String,
    pub label: String,
}

/// Sticker pack contributed by a `stickers`-permitted plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PluginStickerPack {
    pub plugin_name: String,
    pub id: String,
    pub name: String,
    pub cate_id: Option<u64>,
    pub sticker_type: u32,
    pub thumbnail_template: String,
    pub items: Vec<PluginStickerItem>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PluginStickerRegistry {
    packs: Vec<PluginStickerPack>,
}

fn render_sticker_template(template: &str, cate_id: u64, sticker_id: u64) -> String {
    template
        .replace("{cate_id}", &cate_id.to_string())
        .replace("{sticker_id}", &sticker_id.to_string())
}

fn parse_sticker_pack_json(plugin_name: &str, val: &serde_json::Value) -> Option<PluginStickerPack> {
    let raw_id = val.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
    let raw_name = val.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
    let id = if !raw_id.is_empty() {
        raw_id.to_string()
    } else if !raw_name.is_empty() {
        raw_name.to_string()
    } else {
        return None;
    };
    let name = if !raw_name.is_empty() {
        raw_name.to_string()
    } else {
        id.clone()
    };
    let cate_id = val.get("cate_id").and_then(|v| v.as_u64());
    let sticker_type = val
        .get("sticker_type")
        .and_then(|v| v.as_u64())
        .unwrap_or(7) as u32;
    let thumbnail_template = val
        .get("thumbnail_template")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let mut items = Vec::new();
    if let Some(arr) = val.get("items").and_then(|v| v.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let sid = item.get("sticker_id").and_then(|v| v.as_u64());
            let item_cate = item.get("cate_id").and_then(|v| v.as_u64()).or(cate_id);
            let item_type = item
                .get("sticker_type")
                .and_then(|v| v.as_u64())
                .map(|n| n as u32)
                .unwrap_or(sticker_type);
            let raw_item_id = item.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
            let item_id = if !raw_item_id.is_empty() {
                raw_item_id.to_string()
            } else if let Some(s) = sid {
                s.to_string()
            } else {
                format!("item_{idx}")
            };
            let thumb_url = item
                .get("thumb_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let media_url = item
                .get("media_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let raw_label = item
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let label = if !raw_label.is_empty() {
                raw_label.to_string()
            } else if let Some(s) = sid {
                format!("#{s}")
            } else {
                item_id.clone()
            };
            items.push(PluginStickerItem {
                id: item_id,
                sticker_id: sid,
                cate_id: item_cate,
                sticker_type: item_type,
                thumb_url,
                media_url,
                label,
            });
        }
    }

    Some(PluginStickerPack {
        plugin_name: plugin_name.to_string(),
        id,
        name,
        cate_id,
        sticker_type,
        thumbnail_template,
        items,
    })
}

impl PluginStickerRegistry {
    fn clear(&mut self) {
        self.packs.clear();
    }

    fn remove_plugin(&mut self, plugin_name: &str) {
        self.packs.retain(|p| p.plugin_name != plugin_name);
    }

    pub(crate) fn register_pack(&mut self, plugin_name: &str, val: &serde_json::Value) -> bool {
        let Some(pack) = parse_sticker_pack_json(plugin_name, val) else {
            return false;
        };
        self.packs
            .retain(|p| !(p.plugin_name == plugin_name && p.id == pack.id));
        self.packs.push(pack);
        true
    }

    fn packs(&self) -> Vec<PluginStickerPack> {
        self.packs.clone()
    }

    fn resolve_sticker_url(&self, cate_id: u64, sticker_id: u64) -> Option<String> {
        for pack in &self.packs {
            for item in &pack.items {
                let item_cate = item.cate_id.or(pack.cate_id);
                if item.sticker_id == Some(sticker_id) && item_cate == Some(cate_id) {
                    if !item.thumb_url.trim().is_empty() {
                        return Some(item.thumb_url.trim().to_string());
                    }
                    if !pack.thumbnail_template.trim().is_empty() {
                        return Some(render_sticker_template(
                            pack.thumbnail_template.trim(),
                            cate_id,
                            sticker_id,
                        ));
                    }
                }
            }
            if pack.cate_id == Some(cate_id) && !pack.thumbnail_template.trim().is_empty() {
                return Some(render_sticker_template(
                    pack.thumbnail_template.trim(),
                    cate_id,
                    sticker_id,
                ));
            }
        }
        None
    }
}

#[derive(Debug, Clone, Default)]
struct PluginUiManifest {
    badges: Vec<PluginBadge>,
    quick_actions: Vec<PluginQuickAction>,
    settings_schema: Option<PluginSettingsSchema>,
    theme_override: Option<PluginThemeOverride>,
}

#[derive(Debug, Clone, Default)]
struct PluginUiRegistry {
    manifests: HashMap<String, PluginUiManifest>,
    banners: HashMap<(String, String), PluginBanner>,
}

impl PluginUiRegistry {
    fn clear(&mut self) {
        self.manifests.clear();
        self.banners.clear();
    }

    fn remove_plugin(&mut self, plugin_name: &str) {
        self.manifests.remove(plugin_name);
        self.banners.retain(|(owner, _), _| owner != plugin_name);
    }

    fn apply_manifest_json(&mut self, plugin_name: &str, val: &serde_json::Value) {
        let (manifest, banners) = parse_ui_manifest_json(plugin_name, val);
        self.manifests.insert(plugin_name.to_string(), manifest);
        for b in banners {
            self.banners
                .insert((plugin_name.to_string(), b.id.clone()), b);
        }
    }

    fn set_banner(&mut self, plugin_name: &str, id: &str, text: &str, level: &str) -> bool {
        let id = id.trim();
        let text = text.trim();
        if id.is_empty() || text.is_empty() {
            return false;
        }
        let norm_level = match level.trim().to_ascii_lowercase().as_str() {
            "warn" | "warning" => "warn",
            "error" | "danger" => "error",
            "success" | "ok" => "success",
            _ => "info",
        };
        self.banners.insert(
            (plugin_name.to_string(), id.to_string()),
            PluginBanner {
                plugin_name: plugin_name.to_string(),
                id: id.to_string(),
                text: text.chars().take(300).collect(),
                level: norm_level.to_string(),
            },
        );
        true
    }

    fn clear_banner(&mut self, plugin_name: &str, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        self.banners
            .remove(&(plugin_name.to_string(), id.to_string()))
            .is_some()
    }

    fn snapshot(&self) -> PluginUiSnapshot {
        let mut names: Vec<&String> = self.manifests.keys().collect();
        names.sort();
        let mut badges = Vec::new();
        let mut quick_actions = Vec::new();
        let mut settings_schemas = Vec::new();
        let mut theme_override = None;
        for name in names {
            if let Some(m) = self.manifests.get(name) {
                badges.extend(m.badges.iter().cloned());
                quick_actions.extend(m.quick_actions.iter().cloned());
                if let Some(ref schema) = m.settings_schema {
                    if !schema.fields.is_empty() {
                        settings_schemas.push(schema.clone());
                    }
                }
                if theme_override.is_none() {
                    theme_override = m.theme_override.clone();
                }
            }
        }
        let mut banners: Vec<PluginBanner> = self.banners.values().cloned().collect();
        banners.sort_by(|a, b| a.plugin_name.cmp(&b.plugin_name).then(a.id.cmp(&b.id)));
        PluginUiSnapshot {
            badges,
            quick_actions,
            banners,
            settings_schemas,
            theme_override,
        }
    }

    fn theme_override(&self) -> Option<PluginThemeOverride> {
        let mut names: Vec<&String> = self.manifests.keys().collect();
        names.sort();
        for name in names {
            if let Some(ov) = self
                .manifests
                .get(name)
                .and_then(|m| m.theme_override.as_ref())
            {
                return Some(ov.clone());
            }
        }
        None
    }
}

fn json_scalar_to_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn parse_ui_manifest_json(
    plugin_name: &str,
    val: &serde_json::Value,
) -> (PluginUiManifest, Vec<PluginBanner>) {
    let mut manifest = PluginUiManifest::default();
    let mut banners = Vec::new();

    if let Some(arr) = val.get("badges").and_then(|v| v.as_array()) {
        for item in arr {
            let text = item
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if text.is_empty() {
                continue;
            }
            let target = match item
                .get("target")
                .and_then(|v| v.as_str())
                .unwrap_or("thread")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "message" | "msg" => "message".to_string(),
                _ => "thread".to_string(),
            };
            let target_id = item
                .get("target_id")
                .and_then(|v| v.as_str())
                .unwrap_or("*")
                .trim()
                .to_string();
            let color = item
                .get("color")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            manifest.badges.push(PluginBadge {
                plugin_name: plugin_name.to_string(),
                target,
                target_id,
                text: text.chars().take(32).collect(),
                color,
            });
        }
    }

    if let Some(arr) = val.get("quick_actions").and_then(|v| v.as_array()) {
        for item in arr {
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let label = item
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if id.is_empty() || label.is_empty() {
                continue;
            }
            let tooltip = item
                .get("tooltip")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            manifest.quick_actions.push(PluginQuickAction {
                plugin_name: plugin_name.to_string(),
                id,
                label: label.chars().take(32).collect(),
                tooltip,
            });
        }
    }

    if let Some(arr) = val.get("banners").and_then(|v| v.as_array()) {
        for item in arr {
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let text = item
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if id.is_empty() || text.is_empty() {
                continue;
            }
            let level = item
                .get("level")
                .and_then(|v| v.as_str())
                .unwrap_or("info")
                .trim()
                .to_string();
            banners.push(PluginBanner {
                plugin_name: plugin_name.to_string(),
                id,
                text: text.chars().take(300).collect(),
                level,
            });
        }
    }

    let settings_arr = val
        .get("settings")
        .and_then(|v| v.as_array())
        .or_else(|| {
            val.get("settings_schema")
                .and_then(|v| v.get("fields").and_then(|f| f.as_array()).or_else(|| v.as_array()))
        });
    if let Some(arr) = settings_arr {
        let mut fields = Vec::new();
        for item in arr {
            let key = item
                .get("key")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if key.is_empty() {
                continue;
            }
            let label = item
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or(&key)
                .trim()
                .to_string();
            let kind = item
                .get("kind")
                .or_else(|| item.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("text")
                .trim()
                .to_ascii_lowercase();
            let default_value = item
                .get("default")
                .or_else(|| item.get("default_value"))
                .map(json_scalar_to_string)
                .unwrap_or_default();
            let options = item
                .get("options")
                .and_then(|v| v.as_array())
                .map(|opts| {
                    opts.iter()
                        .map(json_scalar_to_string)
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            fields.push(PluginSettingField {
                key,
                label,
                kind,
                default_value,
                options,
            });
        }
        if !fields.is_empty() {
            manifest.settings_schema = Some(PluginSettingsSchema {
                plugin_name: plugin_name.to_string(),
                fields,
            });
        }
    }

    if let Some(th) = val
        .get("theme_override")
        .or_else(|| val.get("theme"))
        .and_then(|v| v.as_object())
    {
        let primary_hex = th
            .get("primary_hex")
            .or_else(|| th.get("primary"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let accent_hex = th
            .get("accent_hex")
            .or_else(|| th.get("accent"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !primary_hex.is_empty() || !accent_hex.is_empty() {
            manifest.theme_override = Some(PluginThemeOverride {
                plugin_name: plugin_name.to_string(),
                primary_hex,
                accent_hex,
            });
        }
    }

    (manifest, banners)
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
    has_ui_perm: bool,
    has_stickers_perm: bool,
    has_net_perm: bool,
}

impl RunTarget {
    fn from_loaded(p: &LoadedPlugin) -> Self {
        Self {
            path: p.path.clone(),
            name: p.name.clone(),
            ast: p.ast.clone(),
            compile_error: p.compile_error.clone(),
            hooks: p.hooks.clone(),
            has_ui_perm: p.permissions.contains(&PluginPermission::Ui),
            has_stickers_perm: p.permissions.contains(&PluginPermission::Stickers),
            has_net_perm: p.permissions.contains(&PluginPermission::Net),
        }
    }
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

fn is_blocked_zalo_host(host_lower: &str) -> bool {
    let endpoint_urls = crate::endpoints::SERVICE_MAP_V3
        .iter()
        .map(|(_, url)| *url)
        .chain([
            crate::endpoints::CONVERS_CTL,
            crate::endpoints::MSG_CHAT,
            crate::endpoints::AUTH,
            crate::endpoints::WPA_CHAT,
            crate::endpoints::GROUP_BOARD,
            crate::endpoints::FRIEND_BOARD,
            crate::endpoints::BOARD,
        ]);
    for ep in endpoint_urls {
        if let Ok(parsed) = reqwest::Url::parse(ep) {
            if let Some(ep_host) = parsed.host_str() {
                if ep_host.eq_ignore_ascii_case(host_lower) {
                    return true;
                }
            }
        }
    }
    false
}

const MAX_HTTP_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

fn plugin_http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    let res = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("http_request: client error: {e}"))
    });
    res.as_ref().map_err(Clone::clone)
}

fn is_loopback_or_unspecified_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified(),
        std::net::IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return true;
            }
            match v6.segments() {
                [0, 0, 0, 0, 0, 0xffff, s6, s7] => {
                    let v4 = std::net::Ipv4Addr::from(((s6 as u32) << 16) | (s7 as u32));
                    v4.is_loopback() || v4.is_unspecified()
                }
                [0, 0, 0, 0, 0, 0, s6, s7] => {
                    let v4 = std::net::Ipv4Addr::from(((s6 as u32) << 16) | (s7 as u32));
                    v4.is_loopback() || v4.is_unspecified()
                }
                _ => false,
            }
        }
    }
}

fn is_loopback_or_unspecified_host(bare_host_lower: &str) -> bool {
    if bare_host_lower == "localhost" || bare_host_lower.ends_with(".localhost") {
        return true;
    }
    bare_host_lower
        .parse::<std::net::IpAddr>()
        .map(is_loopback_or_unspecified_ip)
        .unwrap_or(false)
}

/// Validate an outbound HTTP(S) URL against Zalo service hosts and local API loopback endpoints.
pub fn validate_outbound_url(
    url: &str,
    local_api_port: Option<u16>,
) -> Result<reqwest::Url, String> {
    let parsed = reqwest::Url::parse(url.trim())
        .map_err(|e| format!("http_request: invalid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("http_request: only http and https URLs are allowed".to_string());
    }
    let Some(host) = parsed.host_str() else {
        return Err("http_request: URL missing host".to_string());
    };
    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    let bare_host = host_lower.trim_start_matches('[').trim_end_matches(']');
    if is_blocked_zalo_host(bare_host) {
        return Err(format!(
            "http_request: blocked Zalo service host '{host_lower}'"
        ));
    }
    if let Some(api_port) = local_api_port {
        if parsed.port_or_known_default() == Some(api_port)
            && is_loopback_or_unspecified_host(bare_host)
        {
            return Err(format!(
                "http_request: blocked local API port {api_port}"
            ));
        }
    }
    Ok(parsed)
}

/// Validate an outbound HTTP(S) URL including DNS resolution against local API loopback endpoints.
pub async fn validate_outbound_url_async(
    url: &str,
    local_api_port: Option<u16>,
) -> Result<reqwest::Url, String> {
    let parsed = validate_outbound_url(url, local_api_port)?;
    if let Some(api_port) = local_api_port {
        if parsed.port_or_known_default() == Some(api_port) {
            let bare_host = parsed
                .host_str()
                .unwrap_or("")
                .trim_end_matches('.')
                .trim_start_matches('[')
                .trim_end_matches(']');
            if bare_host.parse::<std::net::IpAddr>().is_err() {
                if let Ok(Ok(addrs)) = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    tokio::net::lookup_host((bare_host, api_port)),
                )
                .await
                {
                    for addr in addrs {
                        if is_loopback_or_unspecified_ip(addr.ip()) {
                            return Err(format!(
                                "http_request: blocked local API port {api_port}"
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(parsed)
}

/// Compute a traversal-safe cache key for a custom plugin sticker item.
pub fn plugin_sticker_cache_key(plugin_name: &str, pack_id: &str, item_id: &str) -> String {
    format!(
        "pstk_{}",
        crate::crypto::md5_hex(&format!("{plugin_name}:{pack_id}:{item_id}"))
    )
}

/// Pure syntactic pre-check for plugin sticker thumbnail/media sources (no disk or DNS I/O).
pub fn is_valid_plugin_sticker_source_syntax(raw: &str, local_api_port: Option<u16>) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return validate_outbound_url(trimmed, local_api_port).is_ok();
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.contains("://") || lower.starts_with("file:") || lower.starts_with("local:") {
        return false;
    }
    if trimmed
        .split(['/', '\\'])
        .any(|seg| seg == ".." || seg.eq_ignore_ascii_case("session.json"))
    {
        return false;
    }
    !Path::new(trimmed)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
}

/// Resolve a local plugin sticker path strictly inside `plugins_dir`.
pub fn resolve_plugin_sticker_local_path(
    plugins_dir: &Path,
    raw: &str,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty plugin sticker path".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.contains("://") || lower.starts_with("file:") || lower.starts_with("local:") {
        return Err(
            "URI schemes like file:// or local:// are not permitted for plugin stickers".to_string(),
        );
    }
    if trimmed
        .split(['/', '\\'])
        .any(|seg| seg == ".." || seg.eq_ignore_ascii_case("session.json"))
    {
        return Err("invalid plugin sticker path segment".to_string());
    }
    let rel = Path::new(trimmed);
    if rel
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("path traversal '..' is not permitted in plugin sticker path".to_string());
    }
    let candidate = if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        plugins_dir.join(rel)
    };
    let canon_root = std::fs::canonicalize(plugins_dir)
        .map_err(|e| format!("plugins directory unavailable: {e}"))?;
    let canon_file = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("plugin sticker file not found: {e}"))?;
    if !canon_file.starts_with(&canon_root) {
        return Err("plugin sticker path escapes plugins directory".to_string());
    }
    if !canon_file.is_file() {
        return Err("plugin sticker path is not a regular file".to_string());
    }
    if canon_file
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("session.json"))
    {
        return Err("access to session.json is forbidden".to_string());
    }
    Ok(canon_file)
}

/// Stream an HTTP response body up to `max_bytes` before buffering or decoding.
pub(crate) async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
        return Err(format!("response body exceeds {max_bytes} byte limit"));
    }
    let cap = resp
        .content_length()
        .map(|n| (n as usize).min(max_bytes))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("read body failed: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response body exceeds {max_bytes} byte limit"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(crate) fn http_request_guarded(
    method: &str,
    url: &str,
    body: Option<&str>,
    headers_json: &str,
    local_api_port: Option<u16>,
) -> Result<(u16, String), String> {
    validate_outbound_url(url, local_api_port)?;

    let http_method = reqwest::Method::from_bytes(method.trim().to_ascii_uppercase().as_bytes())
        .map_err(|e| format!("http_request: invalid HTTP method: {e}"))?;

    let mut header_pairs: Vec<(String, String)> = Vec::new();
    let hdr_trimmed = headers_json.trim();
    if !hdr_trimmed.is_empty() {
        let val: serde_json::Value = serde_json::from_str(hdr_trimmed)
            .map_err(|e| format!("http_request: invalid headers JSON: {e}"))?;
        let Some(obj) = val.as_object() else {
            return Err("http_request: headers JSON must be an object".to_string());
        };
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                header_pairs.push((k.clone(), s.to_string()));
            } else if !v.is_null() {
                header_pairs.push((k.clone(), v.to_string()));
            }
        }
    }

    let url_owned = url.to_string();
    let body_owned = body.map(str::to_string);
    let run_fut = async move {
        let parsed = validate_outbound_url_async(&url_owned, local_api_port).await?;
        let client = plugin_http_client()?;
        let mut req = client.request(http_method, parsed);
        for (k, v) in header_pairs {
            req = req.header(k, v);
        }
        if let Some(b) = body_owned {
            if !b.is_empty() {
                req = req.body(b);
            }
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("http_request: request failed: {e}"))?;
        let status = resp.status().as_u16();
        let bytes = read_bounded_bytes(resp, MAX_HTTP_RESPONSE_BYTES)
            .await
            .map_err(|e| format!("http_request: {e}"))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Ok((status, text))
    };

    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        if matches!(
            handle.runtime_flavor(),
            tokio::runtime::RuntimeFlavor::MultiThread
        ) {
            tokio::task::block_in_place(|| handle.block_on(run_fut))
        } else {
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("http_request: runtime error: {e}"))?;
                rt.block_on(run_fut)
            })
            .join()
            .map_err(|_| "http_request: worker thread panicked".to_string())?
        }
    } else {
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("http_request: runtime error: {e}"))?;
            rt.block_on(run_fut)
        })
        .join()
        .map_err(|_| "http_request: worker thread panicked".to_string())?
    }
}

fn rhai_http_err(msg: String) -> Box<rhai::EvalAltResult> {
    Box::new(rhai::EvalAltResult::ErrorRuntime(
        msg.into(),
        rhai::Position::NONE,
    ))
}

fn rhai_http_result_map(status: u16, body: String) -> Map {
    let mut map = Map::new();
    map.insert("status".into(), Dynamic::from(status as i64));
    map.insert("body".into(), Dynamic::from(body));
    map
}

/// Build the sandboxed per-plugin engine. Host functions only touch the action
/// outbox, the log ring, and the local SQLite store through the bus db path.
#[allow(clippy::too_many_arguments)]
fn build_engine(
    plugin_name: &str,
    db_path: Arc<Mutex<String>>,
    local_api_port: Arc<Mutex<Option<u16>>>,
    actions: Arc<Mutex<Vec<PluginAction>>>,
    logs: Arc<Mutex<Vec<String>>>,
    commands_out: Option<Arc<Mutex<Vec<String>>>>,
    ui_registry: Arc<Mutex<PluginUiRegistry>>,
    sticker_registry: Arc<Mutex<PluginStickerRegistry>>,
    has_ui_perm: bool,
    has_stickers_perm: bool,
    has_net_perm: bool,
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
    {
        let ui_reg = ui_registry.clone();
        let pname = plugin_name.to_string();
        engine.register_fn("register_ui", move |spec: Dynamic| -> bool {
            if !has_ui_perm {
                return false;
            }
            let val = if spec.is_string() {
                let raw = spec.into_string().unwrap_or_default();
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    return false;
                };
                v
            } else {
                dynamic_to_json(spec)
            };
            if let Ok(mut reg) = ui_reg.lock() {
                reg.apply_manifest_json(&pname, &val);
                return true;
            }
            false
        });
    }
    {
        let ui_reg = ui_registry.clone();
        let pname = plugin_name.to_string();
        engine.register_fn("set_banner", move |id: &str, text: &str, level: &str| -> bool {
            if !has_ui_perm {
                return false;
            }
            ui_reg
                .lock()
                .map(|mut reg| reg.set_banner(&pname, id, text, level))
                .unwrap_or(false)
        });
    }
    {
        let ui_reg = ui_registry;
        let pname = plugin_name.to_string();
        engine.register_fn("clear_banner", move |id: &str| -> bool {
            if !has_ui_perm {
                return false;
            }
            ui_reg
                .lock()
                .map(|mut reg| reg.clear_banner(&pname, id))
                .unwrap_or(false)
        });
    }
    {
        let stk_reg = sticker_registry;
        let pname = plugin_name.to_string();
        engine.register_fn("register_sticker_pack", move |spec: Dynamic| -> bool {
            if !has_stickers_perm {
                return false;
            }
            let val = if spec.is_string() {
                let raw = spec.into_string().unwrap_or_default();
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
                    return false;
                };
                v
            } else {
                dynamic_to_json(spec)
            };
            if let Ok(mut reg) = stk_reg.lock() {
                return reg.register_pack(&pname, &val);
            }
            false
        });
    }
    {
        let actions = actions.clone();
        engine.register_fn("show_toast", move |text: &str| -> bool {
            if !has_ui_perm {
                return false;
            }
            let t = text.trim();
            if t.is_empty() {
                return false;
            }
            let short: String = t.chars().take(300).collect();
            if let Ok(mut a) = actions.lock() {
                if a.len() < MAX_ACTIONS_PER_RUN {
                    a.push(PluginAction {
                        kind: "toast".into(),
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
        let api_port = local_api_port.clone();
        engine.register_fn(
            "http_get",
            move |url: &str, headers_json: &str| -> Result<Map, Box<rhai::EvalAltResult>> {
                if !has_net_perm {
                    return Err(rhai_http_err(
                        "permission denied: net permission required".to_string(),
                    ));
                }
                let port = api_port.lock().ok().and_then(|p| *p);
                let (status, body) = http_request_guarded("GET", url, None, headers_json, port)
                    .map_err(rhai_http_err)?;
                Ok(rhai_http_result_map(status, body))
            },
        );
    }
    {
        let api_port = local_api_port;
        engine.register_fn(
            "http_post",
            move |url: &str,
                  body: &str,
                  headers_json: &str|
                  -> Result<Map, Box<rhai::EvalAltResult>> {
                if !has_net_perm {
                    return Err(rhai_http_err(
                        "permission denied: net permission required".to_string(),
                    ));
                }
                let port = api_port.lock().ok().and_then(|p| *p);
                let (status, resp_body) =
                    http_request_guarded("POST", url, Some(body), headers_json, port)
                        .map_err(rhai_http_err)?;
                Ok(rhai_http_result_map(status, resp_body))
            },
        );
    }
    engine
}

/// Loader + receiver: owns the plugins dir, hot-reloads changed files, and
/// dispatches events to every enabled plugin.
pub struct PluginBus {
    dir: PathBuf,
    db_path: Arc<Mutex<String>>,
    local_api_port: Arc<Mutex<Option<u16>>>,
    reload_lock: Mutex<()>,
    state: Mutex<GlobalPluginState>,
    plugins: Mutex<Vec<LoadedPlugin>>,
    native_plugins: Mutex<Vec<NativePlugin>>,
    native_host: Arc<NativeHostState>,
    actions: Arc<Mutex<Vec<PluginAction>>>,
    logs: Arc<Mutex<Vec<String>>>,
    commands: Mutex<HashMap<String, String>>,
    ui_registry: Arc<Mutex<PluginUiRegistry>>,
    sticker_registry: Arc<Mutex<PluginStickerRegistry>>,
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
        let sticker_registry = Arc::new(Mutex::new(PluginStickerRegistry::default()));
        let sticker_permitted_natives = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let net_permitted_natives = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let local_api_port = Arc::new(Mutex::new(None));
        let native_host = Arc::new(NativeHostState {
            db_path: db_path.clone(),
            actions: actions.clone(),
            logs: logs.clone(),
            sticker_registry: sticker_registry.clone(),
            sticker_permitted_natives,
            net_permitted_natives,
            local_api_port: local_api_port.clone(),
        });
        Self {
            dir,
            db_path,
            local_api_port,
            reload_lock: Mutex::new(()),
            state: Mutex::new(state),
            plugins: Mutex::new(Vec::new()),
            native_plugins: Mutex::new(Vec::new()),
            native_host,
            actions,
            logs,
            commands: Mutex::new(HashMap::new()),
            ui_registry: Arc::new(Mutex::new(PluginUiRegistry::default())),
            sticker_registry,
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

    /// Record the active local REST/MCP port so `net` plugins cannot call back into it.
    pub fn set_local_api_port(&self, port: Option<u16>) {
        if let Ok(mut p) = self.local_api_port.lock() {
            *p = port;
        }
    }

    /// Active local REST/MCP port, if running.
    pub fn local_api_port(&self) -> Option<u16> {
        self.local_api_port.lock().ok().and_then(|p| *p)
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
                self.local_api_port.clone(),
                actions.clone(),
                logs.clone(),
                Some(cmds_out.clone()),
                self.ui_registry.clone(),
                self.sticker_registry.clone(),
                target.has_ui_perm,
                target.has_stickers_perm,
                target.has_net_perm,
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

        let mut disabled_names = Vec::new();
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
                        if !p.error_disabled && p.errors >= MAX_CONSECUTIVE_ERRORS {
                            p.error_disabled = true;
                            disabled_names.push(p.name.clone());
                        }
                    }
                }
            }
        }
        self.cleanup_disabled_plugins(&disabled_names);
    }

    fn cleanup_plugin_registries(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        if let Ok(mut reg) = self.ui_registry.lock() {
            for name in names {
                reg.remove_plugin(name);
            }
        }
        if let Ok(mut reg) = self.sticker_registry.lock() {
            for name in names {
                reg.remove_plugin(name);
            }
        }
        if let Ok(mut perms) = self.native_host.sticker_permitted_natives.lock() {
            for name in names {
                perms.remove(name);
            }
        }
        if let Ok(mut perms) = self.native_host.net_permitted_natives.lock() {
            for name in names {
                perms.remove(name);
            }
        }
    }

    fn cleanup_disabled_plugins(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        self.cleanup_plugin_registries(names);
        self.rebuild_commands();
    }

    fn cleanup_disabled_plugin(&self, name: &str) {
        if !name.is_empty() {
            self.cleanup_disabled_plugins(&[name.to_string()]);
        }
    }

    fn apply_rhai_outcomes(&self, outcomes: Vec<RunOutcome>) {
        if outcomes.is_empty() {
            return;
        }
        let mut disabled_names = Vec::new();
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
                        if !p.error_disabled && p.errors >= MAX_CONSECUTIVE_ERRORS {
                            p.error_disabled = true;
                            disabled_names.push(p.name.clone());
                        }
                    }
                }
            }
        }
        self.cleanup_disabled_plugins(&disabled_names);
    }

    fn apply_native_outcomes(&self, outcomes: Vec<(PathBuf, bool, Option<String>)>) {
        if outcomes.is_empty() {
            return;
        }
        let mut disabled_names = Vec::new();
        let mut dropped_runtimes = Vec::new();
        if let Ok(mut natives) = self.native_plugins.lock() {
            for (manifest_path, ok, err) in outcomes {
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
                        if !np.error_disabled && np.errors >= MAX_CONSECUTIVE_ERRORS {
                            np.error_disabled = true;
                            np.enabled = false;
                            if let Some(rt) = np.unload() {
                                dropped_runtimes.push(rt);
                            }
                            disabled_names.push(np.name.clone());
                        }
                    }
                }
            }
        }
        drop(dropped_runtimes);
        self.cleanup_disabled_plugins(&disabled_names);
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
        let on_load_targets;
        let native_on_load;
        let native_ui_targets;
        let mut disabled_names = Vec::new();
        {
            let _reload_guard = self.reload_lock.lock();
            if let Ok(mut reg) = self.ui_registry.lock() {
                reg.clear();
            }
            if let Ok(mut reg) = self.sticker_registry.lock() {
                reg.clear();
            }
            if let Ok(mut perms) = self.native_host.sticker_permitted_natives.lock() {
                perms.clear();
            }
            if let Ok(mut perms) = self.native_host.net_permitted_natives.lock() {
                perms.clear();
            }
            let state = self.state.lock().map(|s| s.clone()).unwrap_or_default();
            let files = self.scan_files();

            let mut new_plugins = Vec::new();
            let mut rhai_on_load = Vec::new();
            for (path, _mtime) in files {
                if new_plugins.len() >= MAX_PLUGINS {
                    break;
                }
                if let Some(p) = self.load_file(&path, &state) {
                    if p.enabled && !p.error_disabled && p.hooks.on_load && !p.loaded_hook_ran {
                        rhai_on_load.push(RunTarget::from_loaded(&p));
                    }
                    new_plugins.push(p);
                }
            }
            on_load_targets = rhai_on_load;
            let old_plugins = if let Ok(mut plugins) = self.plugins.lock() {
                std::mem::replace(&mut *plugins, new_plugins)
            } else {
                Vec::new()
            };
            drop(old_plugins);

            let old_natives = if let Ok(mut natives) = self.native_plugins.lock() {
                std::mem::take(&mut *natives)
            } else {
                Vec::new()
            };
            drop(old_natives);

            let discovered = self.scan_native_manifests();
            let mut new_natives = Vec::new();
            let mut nat_on_load = Vec::new();
            let mut nat_ui_targets = Vec::new();
            let mut sticker_perms = Vec::new();
            let mut net_perms = Vec::new();
            for mut np in discovered {
                if new_natives.len() >= MAX_PLUGINS {
                    break;
                }
                let should_enable =
                    state.is_enabled(&np.name, false) && state.is_native_opted_in(&np.name);
                if should_enable {
                    match np.ensure_loaded(&self.native_host) {
                        Ok(()) => {
                            np.enabled = true;
                            np.error_disabled = false;
                            if np.permissions.contains(&PluginPermission::Stickers) {
                                sticker_perms.push(np.name.clone());
                            }
                            if np.permissions.contains(&PluginPermission::Net) {
                                net_perms.push(np.name.clone());
                            }
                            if let Some(rt) = np.runtime() {
                                if np.permissions.contains(&PluginPermission::Ui) {
                                    nat_ui_targets.push((np.name.clone(), rt.clone()));
                                }
                                nat_on_load.push((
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
                            disabled_names.push(np.name.clone());
                        }
                    }
                }
                new_natives.push(np);
            }
            native_on_load = nat_on_load;
            native_ui_targets = nat_ui_targets;
            if let Ok(mut natives) = self.native_plugins.lock() {
                *natives = new_natives;
            }
            if !sticker_perms.is_empty() {
                if let Ok(mut perms) = self.native_host.sticker_permitted_natives.lock() {
                    perms.extend(sticker_perms);
                }
            }
            if !net_perms.is_empty() {
                if let Ok(mut perms) = self.native_host.net_permitted_natives.lock() {
                    perms.extend(net_perms);
                }
            }
        }
        self.cleanup_plugin_registries(&disabled_names);
        self.run_on_load_hooks(on_load_targets);
        self.run_native_on_load(native_on_load);
        self.collect_native_ui_manifests(native_ui_targets);
        self.rebuild_commands();
    }

    fn collect_native_ui_manifests(&self, targets: Vec<(String, Arc<native::NativeRuntime>)>) {
        for (name, rt) in targets {
            match rt.get_ui_manifest() {
                Ok(raw) => {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        match serde_json::from_str::<serde_json::Value>(trimmed) {
                            Ok(val) => {
                                if let Ok(mut reg) = self.ui_registry.lock() {
                                    reg.apply_manifest_json(&name, &val);
                                }
                            }
                            Err(e) => {
                                push_log(
                                    &self.logs,
                                    &name,
                                    "warn",
                                    &format!("invalid native UI manifest JSON: {e}"),
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    push_log(&self.logs, &name, "warn", &e);
                }
            }
        }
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
            let mut disabled_name = None;
            let mut dropped_rt = None;
            if let Ok(mut natives) = self.native_plugins.lock() {
                if let Some(np) = natives
                    .iter_mut()
                    .find(|n| n.manifest_path == manifest_path)
                {
                    np.loaded_hook_ran = true;
                    if let Some(msg) = err {
                        np.errors += 1;
                        np.last_error = msg;
                        if !np.error_disabled && np.errors >= MAX_CONSECUTIVE_ERRORS {
                            np.error_disabled = true;
                            np.enabled = false;
                            dropped_rt = np.unload();
                            disabled_name = Some(np.name.clone());
                        }
                    }
                }
            }
            drop(dropped_rt);
            if let Some(dname) = disabled_name {
                self.cleanup_disabled_plugin(&dname);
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
        let mut native_on_load = Vec::new();
        let mut native_ui_targets = Vec::new();
        {
            let _reload_guard = self
                .reload_lock
                .lock()
                .map_err(|_| "reload lock poisoned".to_string())?;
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
                            on_load_target = Some(RunTarget::from_loaded(p));
                        }
                    } else {
                        p.loaded_hook_ran = false;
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
                if !enabled {
                    self.cleanup_plugin_registries(&[name.to_string()]);
                }
            } else {
                let (already_loaded, lib_path, abi_version, permissions, manifest_path) = {
                    let natives = self
                        .native_plugins
                        .lock()
                        .map_err(|_| "native plugins lock poisoned".to_string())?;
                    let Some(np) = natives.iter().find(|p| p.name == name) else {
                        return Err(format!("plugin not found: {name}"));
                    };
                    (
                        np.runtime().is_some(),
                        np.lib_path.clone(),
                        np.abi_version,
                        np.permissions.clone(),
                        np.manifest_path.clone(),
                    )
                };

                if enabled {
                    let loaded_rt = if !already_loaded {
                        match native::load_native_runtime(
                            &lib_path,
                            abi_version,
                            &self.native_host,
                        ) {
                            Ok(rt) => Some(rt),
                            Err(e) => {
                                if let Ok(mut natives) = self.native_plugins.lock() {
                                    if let Some(np) = natives.iter_mut().find(|p| p.name == name) {
                                        np.enabled = false;
                                        np.error_disabled = true;
                                        np.errors += 1;
                                        np.last_error = e.clone();
                                    }
                                }
                                push_log(&self.logs, name, "error", &e);
                                self.cleanup_disabled_plugin(name);
                                return Err(e);
                            }
                        }
                    } else {
                        None
                    };

                    {
                        let mut state = self
                            .state
                            .lock()
                            .map_err(|_| "state lock poisoned".to_string())?;
                        state.set_enabled(name, true);
                        state.set_native_opted_in(name, true);
                        if let Err(e) = state.save(&self.state_dir()) {
                            drop(state);
                            drop(loaded_rt);
                            return Err(e);
                        }
                    }

                    let rt_opt = {
                        let mut natives = self
                            .native_plugins
                            .lock()
                            .map_err(|_| "native plugins lock poisoned".to_string())?;
                        let Some(np) = natives.iter_mut().find(|p| p.name == name) else {
                            drop(loaded_rt);
                            return Err(format!("plugin not found: {name}"));
                        };
                        if let Some(rt) = loaded_rt {
                            np.set_runtime(rt);
                        }
                        np.enabled = true;
                        np.error_disabled = false;
                        np.errors = 0;
                        np.last_error.clear();
                        np.runtime().map(|rt| (rt, np.loaded_hook_ran))
                    };

                    if permissions.contains(&PluginPermission::Stickers) {
                        if let Ok(mut perms) = self.native_host.sticker_permitted_natives.lock() {
                            perms.insert(name.to_string());
                        }
                    }
                    if permissions.contains(&PluginPermission::Net) {
                        if let Ok(mut perms) = self.native_host.net_permitted_natives.lock() {
                            perms.insert(name.to_string());
                        }
                    }
                    if let Some((rt, loaded_hook_ran)) = rt_opt {
                        if permissions.contains(&PluginPermission::Ui) {
                            native_ui_targets.push((name.to_string(), rt.clone()));
                        }
                        if !loaded_hook_ran {
                            native_on_load.push((manifest_path, name.to_string(), rt));
                        }
                    }
                } else {
                    {
                        let mut state = self
                            .state
                            .lock()
                            .map_err(|_| "state lock poisoned".to_string())?;
                        state.set_enabled(name, false);
                        state.save(&self.state_dir())?;
                    }
                    let old_rt = {
                        let mut natives = self
                            .native_plugins
                            .lock()
                            .map_err(|_| "native plugins lock poisoned".to_string())?;
                        natives.iter_mut().find(|p| p.name == name).and_then(|np| {
                            np.enabled = false;
                            np.unload()
                        })
                    };
                    drop(old_rt);
                    self.cleanup_plugin_registries(&[name.to_string()]);
                }
            }
        }
        if let Some(target) = on_load_target {
            self.run_on_load_hooks(vec![target]);
        }
        self.run_native_on_load(native_on_load);
        self.collect_native_ui_manifests(native_ui_targets);
        self.rebuild_commands();
        Ok(())
    }

    /// Hot reload: drop removed files, recompile changed/new ones, keep stats
    /// for untouched plugins. Cheap enough to call on every event batch.
    pub fn reload_if_changed(&self) {
        let mut on_load_targets = Vec::new();
        let mut native_on_load = Vec::new();
        let mut native_ui_targets = Vec::new();
        let mut changed_any = false;
        {
            let Ok(_reload_guard) = self.reload_lock.lock() else {
                return;
            };
            let files = self.scan_files();
            let state = self.state.lock().map(|s| s.clone()).unwrap_or_default();
            let existing_meta: Vec<(PathBuf, String, Option<SystemTime>, u64)> =
                match self.plugins.lock() {
                    Ok(ps) => ps
                        .iter()
                        .map(|p| (p.path.clone(), p.name.clone(), p.mtime, p.runs))
                        .collect(),
                    Err(_) => return,
                };

            let mut removed_or_changed_names: Vec<String> = Vec::new();
            let mut has_removals = false;
            for (path, name, _, _) in &existing_meta {
                if !files.iter().any(|(fp, _)| fp == path) {
                    removed_or_changed_names.push(name.clone());
                    has_removals = true;
                    changed_any = true;
                }
            }

            let mut prepared_updates: Vec<(PathBuf, Option<LoadedPlugin>)> = Vec::new();
            for (path, mtime) in &files {
                let existing = existing_meta.iter().find(|(ep, _, _, _)| ep == path);
                let changed = match existing {
                    Some((_, _, old_mtime, _)) => old_mtime != mtime,
                    None => true,
                };
                if !changed {
                    continue;
                }
                changed_any = true;
                if let Some((_, old_name, _, _)) = existing {
                    removed_or_changed_names.push(old_name.clone());
                }
                let loaded = self.load_file(path, &state).map(|mut p| {
                    if let Some((_, _, _, old_runs)) = existing {
                        p.runs = *old_runs;
                    }
                    if p.enabled && !p.error_disabled && p.hooks.on_load && !p.loaded_hook_ran {
                        on_load_targets.push(RunTarget::from_loaded(&p));
                    }
                    p
                });
                prepared_updates.push((path.clone(), loaded));
            }

            if has_removals || !prepared_updates.is_empty() {
                let mut dropped_plugins = Vec::new();
                if let Ok(mut plugins) = self.plugins.lock() {
                    let mut i = 0;
                    while i < plugins.len() {
                        if !files.iter().any(|(fp, _)| *fp == plugins[i].path) {
                            dropped_plugins.push(plugins.remove(i));
                        } else {
                            i += 1;
                        }
                    }
                    for (path, loaded_opt) in prepared_updates {
                        if let Some(p) = loaded_opt {
                            if let Some(pos) = plugins.iter().position(|q| q.path == path) {
                                dropped_plugins.push(std::mem::replace(&mut plugins[pos], p));
                            } else if plugins.len() < MAX_PLUGINS {
                                plugins.push(p);
                            }
                        } else if let Some(pos) = plugins.iter().position(|q| q.path == path) {
                            dropped_plugins.push(plugins.remove(pos));
                        }
                    }
                }
                drop(dropped_plugins);
            }
            if !removed_or_changed_names.is_empty() {
                if let Ok(mut reg) = self.ui_registry.lock() {
                    for name in &removed_or_changed_names {
                        reg.remove_plugin(name);
                    }
                }
                if let Ok(mut reg) = self.sticker_registry.lock() {
                    for name in &removed_or_changed_names {
                        reg.remove_plugin(name);
                    }
                }
            }

            let discovered = self.scan_native_manifests();
            let existing_native_meta: Vec<(PathBuf, String, Option<SystemTime>, u64)> =
                match self.native_plugins.lock() {
                    Ok(ns) => ns
                        .iter()
                        .map(|n| (n.manifest_path.clone(), n.name.clone(), n.mtime, n.runs))
                        .collect(),
                    Err(_) => Vec::new(),
                };
            let mut native_removed_or_changed: Vec<String> = Vec::new();
            let mut native_removed_or_changed_paths: Vec<PathBuf> = Vec::new();
            for (mpath, name, _, _) in &existing_native_meta {
                if !discovered.iter().any(|d| &d.manifest_path == mpath) {
                    native_removed_or_changed.push(name.clone());
                    native_removed_or_changed_paths.push(mpath.clone());
                    changed_any = true;
                }
            }
            let mut native_candidates: Vec<NativePlugin> = Vec::new();
            for mut d in discovered {
                let existing = existing_native_meta
                    .iter()
                    .find(|(mpath, _, _, _)| *mpath == d.manifest_path);
                if let Some((_, old_name, old_mtime, old_runs)) = existing {
                    if *old_mtime == d.mtime {
                        continue;
                    }
                    native_removed_or_changed.push(old_name.clone());
                    native_removed_or_changed_paths.push(d.manifest_path.clone());
                    d.runs = *old_runs;
                }
                changed_any = true;
                native_candidates.push(d);
            }

            if !native_removed_or_changed_paths.is_empty() || !native_candidates.is_empty() {
                let mut old_natives_to_drop = Vec::new();
                if let Ok(mut natives) = self.native_plugins.lock() {
                    let mut i = 0;
                    while i < natives.len() {
                        if native_removed_or_changed_paths.contains(&natives[i].manifest_path) {
                            old_natives_to_drop.push(natives.remove(i));
                        } else {
                            i += 1;
                        }
                    }
                }
                drop(old_natives_to_drop);

                let mut sticker_perms = Vec::new();
                let mut net_perms = Vec::new();
                for d in &mut native_candidates {
                    let should_enable =
                        state.is_enabled(&d.name, false) && state.is_native_opted_in(&d.name);
                    if should_enable {
                        match d.ensure_loaded(&self.native_host) {
                            Ok(()) => {
                                d.enabled = true;
                                d.error_disabled = false;
                                if d.permissions.contains(&PluginPermission::Stickers) {
                                    sticker_perms.push(d.name.clone());
                                }
                                if d.permissions.contains(&PluginPermission::Net) {
                                    net_perms.push(d.name.clone());
                                }
                                if let Some(rt) = d.runtime() {
                                    if d.permissions.contains(&PluginPermission::Ui) {
                                        native_ui_targets.push((d.name.clone(), rt.clone()));
                                    }
                                    native_on_load.push((
                                        d.manifest_path.clone(),
                                        d.name.clone(),
                                        rt,
                                    ));
                                }
                            }
                            Err(e) => {
                                d.enabled = false;
                                d.error_disabled = true;
                                d.errors += 1;
                                d.last_error = e.clone();
                                push_log(&self.logs, &d.name, "error", &e);
                                native_removed_or_changed.push(d.name.clone());
                            }
                        }
                    }
                }

                if let Ok(mut natives) = self.native_plugins.lock() {
                    for d in native_candidates {
                        if natives.len() < MAX_PLUGINS {
                            natives.push(d);
                        }
                    }
                }
                if !native_removed_or_changed.is_empty() {
                    self.cleanup_plugin_registries(&native_removed_or_changed);
                }
                if !sticker_perms.is_empty() {
                    if let Ok(mut perms) = self.native_host.sticker_permitted_natives.lock() {
                        perms.extend(sticker_perms);
                    }
                }
                if !net_perms.is_empty() {
                    if let Ok(mut perms) = self.native_host.net_permitted_natives.lock() {
                        perms.extend(net_perms);
                    }
                }
            }
        }
        self.run_on_load_hooks(on_load_targets);
        self.run_native_on_load(native_on_load);
        self.collect_native_ui_manifests(native_ui_targets);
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
                    has_ui_perm: p.permissions.contains(&PluginPermission::Ui),
                    has_stickers_perm: p.permissions.contains(&PluginPermission::Stickers),
                    has_net_perm: p.permissions.contains(&PluginPermission::Net),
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

                let engine = build_engine(
                    &target.name,
                    db,
                    self.local_api_port.clone(),
                    actions.clone(),
                    logs.clone(),
                    None,
                    self.ui_registry.clone(),
                    self.sticker_registry.clone(),
                    target.has_ui_perm,
                    target.has_stickers_perm,
                    target.has_net_perm,
                );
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

            self.apply_rhai_outcomes(outcomes);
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
            self.apply_native_outcomes(native_outcomes);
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
                        has_ui_perm: p.permissions.contains(&PluginPermission::Ui),
                        has_stickers_perm: p.permissions.contains(&PluginPermission::Stickers),
                        has_net_perm: p.permissions.contains(&PluginPermission::Net),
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
                    let engine = build_engine(
                        &t.name,
                        db,
                        self.local_api_port.clone(),
                        actions.clone(),
                        logs.clone(),
                        None,
                        self.ui_registry.clone(),
                        self.sticker_registry.clone(),
                        t.has_ui_perm,
                        t.has_stickers_perm,
                        t.has_net_perm,
                    );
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

        self.apply_rhai_outcomes(rhai_outcomes);
        self.apply_native_outcomes(native_outcomes);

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
                    has_ui_perm: p.permissions.contains(&PluginPermission::Ui),
                    has_stickers_perm: p.permissions.contains(&PluginPermission::Stickers),
                    has_net_perm: p.permissions.contains(&PluginPermission::Net),
                })
        });
        if let Some(target) = rhai_target {
            if let Some(ast) = target.ast {
                let db_path = self.db_path.lock().map(|d| d.clone()).unwrap_or_default();
                let actions: Arc<Mutex<Vec<PluginAction>>> = Arc::new(Mutex::new(Vec::new()));
                let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
                let db = Arc::new(Mutex::new(db_path));
                let engine = build_engine(
                    &target.name,
                    db,
                    self.local_api_port.clone(),
                    actions.clone(),
                    logs.clone(),
                    None,
                    self.ui_registry.clone(),
                    self.sticker_registry.clone(),
                    target.has_ui_perm,
                    target.has_stickers_perm,
                    target.has_net_perm,
                );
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
                self.apply_rhai_outcomes(vec![RunOutcome {
                    path: target.path,
                    ran: true,
                    ok: err.is_none(),
                    error: err,
                }]);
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
            let ok = err.is_none();
            self.apply_native_outcomes(vec![(manifest_path, ok, err)]);
        }
    }

    /// Snapshot of all declarative UI contributions from enabled `ui`-permitted plugins.
    pub fn ui_snapshot(&self) -> PluginUiSnapshot {
        self.ui_registry
            .lock()
            .map(|r| r.snapshot())
            .unwrap_or_default()
    }

    /// All sticker packs contributed by enabled `stickers`-permitted plugins.
    pub fn sticker_packs(&self) -> Vec<PluginStickerPack> {
        self.sticker_registry
            .lock()
            .map(|r| r.packs())
            .unwrap_or_default()
    }

    /// Resolve a custom sticker thumbnail URL from enabled `stickers`-permitted plugins.
    pub fn resolve_sticker_url(&self, cate_id: u64, sticker_id: u64) -> Option<String> {
        self.sticker_registry
            .lock()
            .ok()
            .and_then(|r| r.resolve_sticker_url(cate_id, sticker_id))
    }

    /// Optional active theme override from an enabled `ui`-permitted plugin.
    pub fn theme_override(&self) -> Option<PluginThemeOverride> {
        self.ui_registry
            .lock()
            .ok()
            .and_then(|r| r.theme_override())
    }

    /// Programmatically set or update a top-of-chat banner for a `ui`-permitted plugin.
    pub fn set_banner(&self, plugin_name: &str, id: &str, text: &str, level: &str) -> bool {
        let allowed = self
            .plugins
            .lock()
            .map(|ps| {
                ps.iter().any(|p| {
                    p.name == plugin_name
                        && p.enabled
                        && !p.error_disabled
                        && p.permissions.contains(&PluginPermission::Ui)
                })
            })
            .unwrap_or(false)
            || self
                .native_plugins
                .lock()
                .map(|ns| {
                    ns.iter().any(|n| {
                        n.name == plugin_name
                            && n.enabled
                            && !n.error_disabled
                            && n.permissions.contains(&PluginPermission::Ui)
                    })
                })
                .unwrap_or(false);
        if !allowed {
            return false;
        }
        self.ui_registry
            .lock()
            .map(|mut r| r.set_banner(plugin_name, id, text, level))
            .unwrap_or(false)
    }

    /// Clear a banner owned by `plugin_name`.
    pub fn clear_banner(&self, plugin_name: &str, id: &str) -> bool {
        self.ui_registry
            .lock()
            .map(|mut r| r.clear_banner(plugin_name, id))
            .unwrap_or(false)
    }

    /// Dispatch a quick-action button click to the owning `ui`-permitted plugin.
    pub fn emit_ui_action(&self, plugin_name: &str, action_id: &str, thread_id: &str) {
        self.reload_if_changed();
        let ev = PluginEvent {
            kind: "ui_action".into(),
            thread_id: thread_id.to_string(),
            action_id: action_id.to_string(),
            command: action_id.to_string(),
            ..Default::default()
        };

        let rhai_target: Option<RunTarget> = self.plugins.lock().ok().and_then(|ps| {
            ps.iter()
                .find(|p| {
                    p.name == plugin_name
                        && p.enabled
                        && !p.error_disabled
                        && p.hooks.on_ui_action
                        && p.permissions.contains(&PluginPermission::Ui)
                })
                .map(|p| RunTarget {
                    path: p.path.clone(),
                    name: p.name.clone(),
                    ast: p.ast.clone(),
                    compile_error: p.compile_error.clone(),
                    hooks: p.hooks.clone(),
                    has_ui_perm: true,
                    has_stickers_perm: p.permissions.contains(&PluginPermission::Stickers),
                    has_net_perm: p.permissions.contains(&PluginPermission::Net),
                })
        });
        if let Some(target) = rhai_target {
            if let Some(ast) = target.ast {
                let db_path = self.db_path.lock().map(|d| d.clone()).unwrap_or_default();
                let actions: Arc<Mutex<Vec<PluginAction>>> = Arc::new(Mutex::new(Vec::new()));
                let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
                let db = Arc::new(Mutex::new(db_path));
                let engine = build_engine(
                    &target.name,
                    db,
                    self.local_api_port.clone(),
                    actions.clone(),
                    logs.clone(),
                    None,
                    self.ui_registry.clone(),
                    self.sticker_registry.clone(),
                    target.has_ui_perm,
                    target.has_stickers_perm,
                    target.has_net_perm,
                );
                let ev_map = ev.to_map();
                let mut scope = Scope::new();
                scope.push("ev", Dynamic::from(ev_map.clone()));
                scope.push("plugin_name", target.name.clone());
                let res = engine.call_fn::<Dynamic>(
                    &mut scope,
                    &ast,
                    "on_ui_action",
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
                self.apply_rhai_outcomes(vec![RunOutcome {
                    path: target.path,
                    ran: true,
                    ok: err.is_none(),
                    error: err,
                }]);
            }
            return;
        }

        let native_target = self.native_plugins.lock().ok().and_then(|ns| {
            ns.iter()
                .find(|n| {
                    n.name == plugin_name
                        && n.enabled
                        && !n.error_disabled
                        && n.permissions.contains(&PluginPermission::Ui)
                })
                .and_then(|n| n.runtime().map(|rt| (n.manifest_path.clone(), rt)))
        });
        if let Some((manifest_path, rt)) = native_target {
            let res = rt.call_event(&ev.to_json_string());
            let err = match res {
                Ok(_) => None,
                Err(e) => {
                    push_log(&self.logs, plugin_name, "error", &e);
                    Some(e)
                }
            };
            let ok = err.is_none();
            self.apply_native_outcomes(vec![(manifest_path, ok, err)]);
        }
    }

    /// Save a plugin setting value into the active account's SQLite KV store (`plugin_<name>__<key>`).
    pub fn save_plugin_setting(&self, plugin_name: &str, key: &str, value: &str) -> bool {
        let dbp = current_db(&self.db_path);
        if dbp.is_empty() || plugin_name.is_empty() || key.is_empty() {
            return false;
        }
        let scoped_key = format!("plugin_{plugin_name}__{key}");
        crate::store::MessageStore::open(&dbp)
            .and_then(|mut s| {
                s.thread_kv_set(PLUGIN_KV_THREAD, &scoped_key, value)?;
                Ok(())
            })
            .is_ok()
    }

    /// Read a plugin setting value from the active account's SQLite KV store (`plugin_<name>__<key>`).
    pub fn get_plugin_setting(&self, plugin_name: &str, key: &str) -> String {
        let dbp = current_db(&self.db_path);
        if dbp.is_empty() || plugin_name.is_empty() || key.is_empty() {
            return String::new();
        }
        let scoped_key = format!("plugin_{plugin_name}__{key}");
        crate::store::MessageStore::open(&dbp)
            .ok()
            .and_then(|s| s.thread_kv_get(PLUGIN_KV_THREAD, &scoped_key))
            .unwrap_or_default()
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

    /// Invoke an `integration`-permitted plugin's `on_api` handler for `POST /api/v1/plugins/ext/{id}/{route}`.
    pub fn call_api_route(
        &self,
        plugin_id: &str,
        route: &str,
        body: &str,
    ) -> Result<(u16, String), String> {
        self.reload_if_changed();
        let ev = PluginEvent {
            kind: "api".into(),
            route: route.to_string(),
            text: body.to_string(),
            ..Default::default()
        };

        let rhai_lookup: Option<Result<RunTarget, String>> =
            self.plugins.lock().ok().and_then(|ps| {
                ps.iter().find(|p| p.name == plugin_id).map(|p| {
                    if !p.enabled || p.error_disabled {
                        return Err(format!("Plugin '{plugin_id}' is disabled"));
                    }
                    if !p.permissions.contains(&PluginPermission::Integration) {
                        return Err(format!(
                            "Plugin '{plugin_id}' lacks integration permission"
                        ));
                    }
                    if !p.hooks.on_api {
                        return Err(format!("Plugin '{plugin_id}' has no on_api handler"));
                    }
                    Ok(RunTarget {
                        path: p.path.clone(),
                        name: p.name.clone(),
                        ast: p.ast.clone(),
                        compile_error: p.compile_error.clone(),
                        hooks: p.hooks.clone(),
                        has_ui_perm: p.permissions.contains(&PluginPermission::Ui),
                        has_stickers_perm: p.permissions.contains(&PluginPermission::Stickers),
                        has_net_perm: p.permissions.contains(&PluginPermission::Net),
                    })
                })
            });

        if let Some(res) = rhai_lookup {
            let target = res?;
            let ast = target.ast.ok_or_else(|| {
                target
                    .compile_error
                    .clone()
                    .unwrap_or_else(|| "compile: unknown error".to_string())
            })?;
            let db_path = self.db_path.lock().map(|d| d.clone()).unwrap_or_default();
            let actions: Arc<Mutex<Vec<PluginAction>>> = Arc::new(Mutex::new(Vec::new()));
            let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let db = Arc::new(Mutex::new(db_path));
            let engine = build_engine(
                &target.name,
                db,
                self.local_api_port.clone(),
                actions.clone(),
                logs.clone(),
                None,
                self.ui_registry.clone(),
                self.sticker_registry.clone(),
                target.has_ui_perm,
                target.has_stickers_perm,
                target.has_net_perm,
            );
            let ev_map = ev.to_map();
            let mut scope = Scope::new();
            scope.push("ev", Dynamic::from(ev_map.clone()));
            scope.push("plugin_name", target.name.clone());
            let call_res =
                engine.call_fn::<Dynamic>(&mut scope, &ast, "on_api", (Dynamic::from(ev_map),));
            let (out, err) = match call_res {
                Ok(val) => {
                    let parsed = if val.is_unit() {
                        (200, "{}".to_string())
                    } else if val.is_string() {
                        (200, val.into_string().unwrap_or_default())
                    } else {
                        extract_api_status_body(dynamic_to_json(val))
                    };
                    (Ok(parsed), None)
                }
                Err(e) => {
                    let msg = e.to_string();
                    push_log(&logs, &target.name, "error", &msg);
                    (Err(msg.clone()), Some(msg))
                }
            };
            Self::flush_run(&logs, &actions, &self.logs, &self.actions);
            self.apply_rhai_outcomes(vec![RunOutcome {
                path: target.path,
                ran: true,
                ok: err.is_none(),
                error: err,
            }]);
            return out;
        }

        let native_lookup: Option<Result<(PathBuf, Arc<native::NativeRuntime>), String>> =
            self.native_plugins.lock().ok().and_then(|ns| {
                ns.iter().find(|n| n.name == plugin_id).map(|n| {
                    if !n.enabled || n.error_disabled {
                        return Err(format!("Plugin '{plugin_id}' is disabled"));
                    }
                    if !n.permissions.contains(&PluginPermission::Integration) {
                        return Err(format!(
                            "Plugin '{plugin_id}' lacks integration permission"
                        ));
                    }
                    let rt = n
                        .runtime()
                        .ok_or_else(|| format!("Plugin '{plugin_id}' is not loaded"))?;
                    Ok((n.manifest_path.clone(), rt))
                })
            });

        if let Some(res) = native_lookup {
            let (manifest_path, rt) = res?;
            let call_res = rt.call_event(&ev.to_json_string());
            let (out, err) = match call_res {
                Ok(raw) => {
                    let trimmed = raw.trim();
                    let parsed = if trimmed.is_empty() {
                        (200, "{}".to_string())
                    } else if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                        extract_api_status_body(val)
                    } else {
                        (200, trimmed.to_string())
                    };
                    (Ok(parsed), None)
                }
                Err(e) => {
                    push_log(&self.logs, plugin_id, "error", &e);
                    (Err(e.clone()), Some(e))
                }
            };
            let ok = err.is_none();
            self.apply_native_outcomes(vec![(manifest_path, ok, err)]);
            return out;
        }

        Err(format!("Plugin '{plugin_id}' not found"))
    }
}

fn extract_api_status_body(val: serde_json::Value) -> (u16, String) {
    if let Some(obj) = val.as_object() {
        if let Some(status) = obj
            .get("status")
            .and_then(|v| v.as_u64())
            .and_then(|n| u16::try_from(n).ok())
            .filter(|&s| (100..=599).contains(&s))
        {
            let body = match obj.get("body") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => val.to_string(),
            };
            return (status, body);
        }
    }
    (200, val.to_string())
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

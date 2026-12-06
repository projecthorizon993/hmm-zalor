//! Global plugin permissions and persisted enable/opt-in state.
//!
//! Stored in `<data-dir>/plugins-state.json` so enable/disable toggles and
//! native plugin approvals apply globally across accounts and before login.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

const STATE_FILE_NAME: &str = "plugins-state.json";

/// Capabilities a plugin may request in its manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginPermission {
    Messages,
    Ui,
    Calls,
    Stickers,
    Net,
    Integration,
}

impl PluginPermission {
    /// Parse a single permission token (case-insensitive).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "messages" => Some(Self::Messages),
            "ui" => Some(Self::Ui),
            "calls" => Some(Self::Calls),
            "stickers" => Some(Self::Stickers),
            "net" => Some(Self::Net),
            "integration" => Some(Self::Integration),
            _ => None,
        }
    }

    /// Canonical lowercase identifier for serialization and UI chips.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Messages => "messages",
            Self::Ui => "ui",
            Self::Calls => "calls",
            Self::Stickers => "stickers",
            Self::Net => "net",
            Self::Integration => "integration",
        }
    }

    /// Parse a comma-separated list of permissions, deduplicating while preserving order.
    pub fn parse_list(raw: &str) -> Vec<Self> {
        let mut out = Vec::new();
        for tok in raw.split(',') {
            if let Some(perm) = Self::parse(tok) {
                if !out.contains(&perm) {
                    out.push(perm);
                }
            }
        }
        out
    }
}

/// Global plugin enablement and native opt-in approvals persisted across restarts.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct GlobalPluginState {
    pub enabled_overrides: HashMap<String, bool>,
    pub native_opted_in: HashMap<String, bool>,
}

impl GlobalPluginState {
    fn state_path(dir: &Path) -> PathBuf {
        dir.join(STATE_FILE_NAME)
    }

    /// Load `<dir>/plugins-state.json`, returning defaults if missing or unreadable.
    pub fn load(dir: &Path) -> Self {
        let path = Self::state_path(dir);
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    /// Persist state to `<dir>/plugins-state.json`.
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("create state dir: {e}"))?;
        let json =
            serde_json::to_string_pretty(self).map_err(|e| format!("serialize state: {e}"))?;
        std::fs::write(Self::state_path(dir), json).map_err(|e| format!("write state: {e}"))
    }

    /// Effective enabled state for `id`, falling back to `default` when no override exists.
    pub fn is_enabled(&self, id: &str, default: bool) -> bool {
        self.enabled_overrides.get(id).copied().unwrap_or(default)
    }

    /// Record an explicit enable/disable override for `id`.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) {
        self.enabled_overrides.insert(id.to_string(), enabled);
    }

    /// Whether a native dynamic library plugin has been explicitly opted in by the user.
    pub fn is_native_opted_in(&self, id: &str) -> bool {
        self.native_opted_in.get(id).copied().unwrap_or(false)
    }

    /// Record native opt-in approval for `id`.
    pub fn set_native_opted_in(&mut self, id: &str, opted_in: bool) {
        self.native_opted_in.insert(id.to_string(), opted_in);
    }
}

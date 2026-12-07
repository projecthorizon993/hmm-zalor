//! Cross-platform native dynamic library plugin loader with deferred loading.
//!
//! Native plugins live under `<plugins-dir>/native/<folder>/plugin.json` and are
//! discovered purely by reading their JSON manifest. `LoadLibraryW` / `dlopen` is
//! never invoked until the user explicitly enables and opts in to the plugin.

use std::ffi::{c_void, CString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::plugins::abi::{
    free_raw_bytes, str_from_raw, write_raw_bytes, CtdozHostApi, CtdozPluginInitFn,
    CtdozPluginVTable, CTDOZ_ABI_ERR_INTERNAL, CTDOZ_ABI_ERR_INVALID, CTDOZ_ABI_ERR_PERMISSION,
    CTDOZ_ABI_OK, CTDOZ_PLUGIN_ABI_VERSION, CTDOZ_PLUGIN_INIT_SYMBOL,
};
use crate::plugins::{
    normalize_command, push_log, PluginAction, PluginPermission, PluginStickerRegistry,
    PLUGIN_KV_THREAD,
};

const MAX_NATIVE_OUTBOX: usize = 256;

std::thread_local! {
    static SCOPED_NATIVE_ACTIONS: std::cell::RefCell<Option<Arc<Mutex<Vec<PluginAction>>>>> =
        const { std::cell::RefCell::new(None) };
}

/// RAII guard that routes `host_dispatch_action` on the current thread to a
/// scoped action vector instead of the shared `PluginBus.actions` queue.
pub(crate) struct ScopedActionSinkGuard {
    prev: Option<Arc<Mutex<Vec<PluginAction>>>>,
}

impl ScopedActionSinkGuard {
    pub fn new(sink: Arc<Mutex<Vec<PluginAction>>>) -> Self {
        let prev = SCOPED_NATIVE_ACTIONS.with(|cell| cell.borrow_mut().replace(sink));
        Self { prev }
    }
}

impl Drop for ScopedActionSinkGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        SCOPED_NATIVE_ACTIONS.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

/// Shared host state passed through `CtdozHostApi::host_ctx`.
pub(crate) struct NativeHostState {
    pub db_path: Arc<Mutex<String>>,
    pub actions: Arc<Mutex<Vec<PluginAction>>>,
    pub logs: Arc<Mutex<Vec<String>>>,
    pub sticker_registry: Arc<Mutex<PluginStickerRegistry>>,
    pub sticker_permitted_natives: Arc<Mutex<std::collections::HashSet<String>>>,
    pub net_permitted_natives: Arc<Mutex<std::collections::HashSet<String>>>,
    pub local_api_port: Arc<Mutex<Option<u16>>>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default)]
struct NativeManifest {
    id: String,
    name: String,
    version: String,
    entry: String,
    abi_version: u32,
    description: String,
    permissions: Vec<String>,
    commands: Vec<String>,
}

impl Default for NativeManifest {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            version: String::new(),
            entry: String::new(),
            abi_version: CTDOZ_PLUGIN_ABI_VERSION,
            description: String::new(),
            permissions: Vec::new(),
            commands: Vec::new(),
        }
    }
}

/// OS dynamic library handle closed automatically on drop.
///
/// # Safety
/// OS module handles are process-wide and `NativeRuntime::call_lock` serializes FFI calls.
pub(crate) struct DynLib {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HMODULE,
    #[cfg(unix)]
    handle: *mut c_void,
}

unsafe impl Send for DynLib {}
unsafe impl Sync for DynLib {}

impl DynLib {
    #[cfg(windows)]
    pub fn open(path: &Path) -> Result<Self, String> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::GetLastError;
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
        if handle.is_null() {
            let code = unsafe { GetLastError() };
            return Err(format!(
                "LoadLibraryW failed for {} (win32 error {code})",
                path.display()
            ));
        }
        Ok(Self { handle })
    }

    #[cfg(unix)]
    pub fn open(path: &Path) -> Result<Self, String> {
        use std::ffi::CStr;
        use std::os::unix::ffi::OsStrExt;

        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("invalid path with NUL byte: {}", path.display()))?;
        let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            let err_ptr = unsafe { libc::dlerror() };
            let detail = if err_ptr.is_null() {
                "unknown dlopen error".to_string()
            } else {
                unsafe { CStr::from_ptr(err_ptr) }
                    .to_string_lossy()
                    .into_owned()
            };
            return Err(format!("dlopen failed for {}: {detail}", path.display()));
        }
        Ok(Self { handle })
    }

    #[cfg(not(any(windows, unix)))]
    pub fn open(path: &Path) -> Result<Self, String> {
        Err(format!(
            "native dynamic libraries are unsupported on this OS ({})",
            path.display()
        ))
    }

    #[cfg(windows)]
    pub fn get_init_fn(&self) -> Result<CtdozPluginInitFn, String> {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

        let sym = CString::new(CTDOZ_PLUGIN_INIT_SYMBOL)
            .map_err(|_| "invalid init symbol name".to_string())?;
        let proc = unsafe { GetProcAddress(self.handle, sym.as_ptr().cast::<u8>()) };
        let func = proc.ok_or_else(|| format!("missing symbol `{CTDOZ_PLUGIN_INIT_SYMBOL}`"))?;
        Ok(unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, CtdozPluginInitFn>(func)
        })
    }

    #[cfg(unix)]
    pub fn get_init_fn(&self) -> Result<CtdozPluginInitFn, String> {
        let sym = CString::new(CTDOZ_PLUGIN_INIT_SYMBOL)
            .map_err(|_| "invalid init symbol name".to_string())?;
        let ptr = unsafe { libc::dlsym(self.handle, sym.as_ptr()) };
        if ptr.is_null() {
            return Err(format!("missing symbol `{CTDOZ_PLUGIN_INIT_SYMBOL}`"));
        }
        Ok(unsafe { std::mem::transmute::<*mut c_void, CtdozPluginInitFn>(ptr) })
    }

    #[cfg(not(any(windows, unix)))]
    pub fn get_init_fn(&self) -> Result<CtdozPluginInitFn, String> {
        Err("native dynamic libraries are unsupported on this OS".to_string())
    }
}

impl Drop for DynLib {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            if !self.handle.is_null() {
                unsafe {
                    windows_sys::Win32::Foundation::FreeLibrary(self.handle);
                }
            }
        }
        #[cfg(unix)]
        {
            if !self.handle.is_null() {
                unsafe {
                    libc::dlclose(self.handle);
                }
            }
        }
    }
}

/// Live loaded native plugin runtime kept alive via `Arc` across concurrent calls.
///
/// `vtable` function pointers are invoked under `call_lock` and `_lib` stays alive until drop.
pub(crate) struct NativeRuntime {
    vtable: CtdozPluginVTable,
    _lib: DynLib,
    _host_state: Arc<NativeHostState>,
    call_lock: Mutex<()>,
}

unsafe impl Send for NativeRuntime {}
unsafe impl Sync for NativeRuntime {}

impl Drop for NativeRuntime {
    fn drop(&mut self) {
        if let Some(on_unload) = self.vtable.on_unload {
            unsafe {
                on_unload(self.vtable.plugin_ctx);
            }
        }
    }
}

impl NativeRuntime {
    pub fn call_on_load(&self) -> Result<(), String> {
        let Some(on_load) = self.vtable.on_load else {
            return Ok(());
        };
        let _guard = self
            .call_lock
            .lock()
            .map_err(|_| "native runtime lock poisoned".to_string())?;
        let rc = unsafe { on_load(self.vtable.plugin_ctx) };
        if rc == CTDOZ_ABI_OK {
            Ok(())
        } else {
            Err(format!("native on_load failed with code {rc}"))
        }
    }

    pub fn call_event(&self, ev_json: &str) -> Result<String, String> {
        let on_event = self
            .vtable
            .on_event
            .ok_or_else(|| "native plugin vtable has null on_event".to_string())?;
        let free_str = self
            .vtable
            .free_str
            .ok_or_else(|| "native plugin vtable has null free_str".to_string())?;
        let _guard = self
            .call_lock
            .lock()
            .map_err(|_| "native runtime lock poisoned".to_string())?;

        let mut out_ptr: *mut u8 = std::ptr::null_mut();
        let mut out_len: usize = 0;
        let rc = unsafe {
            on_event(
                self.vtable.plugin_ctx,
                ev_json.as_ptr(),
                ev_json.len(),
                &mut out_ptr,
                &mut out_len,
            )
        };
        let result_str = read_and_free_plugin_str(out_ptr, out_len, free_str);
        if rc == CTDOZ_ABI_OK {
            result_str
        } else {
            let detail = result_str.unwrap_or_default();
            if detail.is_empty() {
                Err(format!("native on_event failed with code {rc}"))
            } else {
                Err(format!("native on_event failed ({rc}): {detail}"))
            }
        }
    }

    pub fn get_ui_manifest(&self) -> Result<String, String> {
        let Some(get_ui) = self.vtable.get_ui_manifest else {
            return Ok(String::new());
        };
        let free_str = self
            .vtable
            .free_str
            .ok_or_else(|| "native plugin vtable has null free_str".to_string())?;
        let _guard = self
            .call_lock
            .lock()
            .map_err(|_| "native runtime lock poisoned".to_string())?;

        let mut out_ptr: *mut u8 = std::ptr::null_mut();
        let mut out_len: usize = 0;
        let rc = unsafe { get_ui(self.vtable.plugin_ctx, &mut out_ptr, &mut out_len) };
        let result_str = read_and_free_plugin_str(out_ptr, out_len, free_str);
        if rc == CTDOZ_ABI_OK {
            result_str
        } else {
            Err(format!("native get_ui_manifest failed with code {rc}"))
        }
    }
}

fn read_and_free_plugin_str(
    out_ptr: *mut u8,
    out_len: usize,
    free_str: unsafe extern "C" fn(*mut u8, usize),
) -> Result<String, String> {
    if out_ptr.is_null() {
        return Ok(String::new());
    }
    let parsed = unsafe { str_from_raw(out_ptr, out_len) }.map(str::to_owned);
    unsafe {
        free_str(out_ptr, out_len);
    }
    parsed.ok_or_else(|| "native plugin returned invalid UTF-8".to_string())
}

/// Discovered native plugin entry (deferred until explicitly enabled).
pub(crate) struct NativePlugin {
    pub name: String,
    pub version: String,
    pub description: String,
    pub permissions: Vec<PluginPermission>,
    pub commands: Vec<String>,
    pub manifest_path: PathBuf,
    pub lib_path: PathBuf,
    pub abi_version: u32,
    pub mtime: Option<SystemTime>,
    pub enabled: bool,
    pub error_disabled: bool,
    pub runs: u64,
    pub errors: u32,
    pub last_error: String,
    pub loaded_hook_ran: bool,
    runtime: Option<Arc<NativeRuntime>>,
}

/// Load the native dynamic library and validate its ABI vtable without holding bus locks.
pub(crate) fn load_native_runtime(
    lib_path: &Path,
    abi_version: u32,
    host_state: &Arc<NativeHostState>,
) -> Result<Arc<NativeRuntime>, String> {
    if abi_version != CTDOZ_PLUGIN_ABI_VERSION {
        return Err(format!(
            "ABI version mismatch in plugin.json: expected {CTDOZ_PLUGIN_ABI_VERSION}, got {abi_version}"
        ));
    }

    let lib = DynLib::open(lib_path)?;
    let init_fn = lib.get_init_fn()?;
    let host_api = build_host_api(host_state);
    let vtable_ptr = unsafe { init_fn(&host_api, CTDOZ_PLUGIN_ABI_VERSION) };
    if vtable_ptr.is_null() {
        return Err("ctdoz_plugin_init returned null vtable".to_string());
    }
    let vtable = unsafe { *vtable_ptr };
    if vtable.abi_version != CTDOZ_PLUGIN_ABI_VERSION {
        return Err(format!(
            "ABI version mismatch: expected {CTDOZ_PLUGIN_ABI_VERSION}, got {}",
            vtable.abi_version
        ));
    }
    if vtable.on_event.is_none() {
        return Err("native plugin vtable has null on_event".to_string());
    }
    if vtable.free_str.is_none() {
        return Err("native plugin vtable has null free_str".to_string());
    }

    Ok(Arc::new(NativeRuntime {
        vtable,
        _lib: lib,
        _host_state: host_state.clone(),
        call_lock: Mutex::new(()),
    }))
}

impl NativePlugin {
    /// Discover `<plugins-dir>/native/<folder>/plugin.json` without loading any dynamic library.
    pub fn discover(dir: &Path) -> Vec<NativePlugin> {
        let native_root = dir.join("native");
        let Ok(entries) = std::fs::read_dir(&native_root) else {
            return Vec::new();
        };

        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();

        let mut out = Vec::new();
        for folder in dirs {
            let manifest_path = folder.join("plugin.json");
            let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_str::<NativeManifest>(&raw) else {
                continue;
            };

            let folder_name = folder
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("native-plugin");
            let name = if !manifest.id.trim().is_empty() {
                manifest.id.trim().to_string()
            } else if !manifest.name.trim().is_empty() {
                manifest.name.trim().to_string()
            } else {
                folder_name.to_string()
            };
            let version = if manifest.version.trim().is_empty() {
                "0.0.0".to_string()
            } else {
                manifest.version.trim().to_string()
            };

            let mut permissions = Vec::new();
            for raw_perm in &manifest.permissions {
                if let Some(perm) = PluginPermission::parse(raw_perm) {
                    if !permissions.contains(&perm) {
                        permissions.push(perm);
                    }
                }
            }
            if permissions.is_empty() {
                permissions.push(PluginPermission::Messages);
            }

            let lib_path = resolve_entry_path(&folder, manifest.entry.trim());
            let mtime = std::fs::metadata(&manifest_path)
                .and_then(|m| m.modified())
                .ok();
            let mut commands = Vec::new();
            for raw_cmd in &manifest.commands {
                let norm = normalize_command(raw_cmd);
                if !norm.is_empty()
                    && !norm.chars().any(char::is_whitespace)
                    && !commands.contains(&norm)
                {
                    commands.push(norm);
                }
            }

            out.push(NativePlugin {
                name,
                version,
                description: manifest.description,
                permissions,
                commands,
                manifest_path,
                lib_path,
                abi_version: manifest.abi_version,
                mtime,
                enabled: false,
                error_disabled: false,
                runs: 0,
                errors: 0,
                last_error: String::new(),
                loaded_hook_ran: false,
                runtime: None,
            });
        }
        out
    }

    /// Load the dynamic library and validate its vtable if not already loaded.
    pub fn ensure_loaded(&mut self, host_state: &Arc<NativeHostState>) -> Result<(), String> {
        if self.runtime.is_some() {
            return Ok(());
        }
        self.runtime = Some(load_native_runtime(
            &self.lib_path,
            self.abi_version,
            host_state,
        )?);
        Ok(())
    }

    pub fn set_runtime(&mut self, rt: Arc<NativeRuntime>) {
        self.runtime = Some(rt);
    }

    /// Detach the runtime handle so the caller can drop it (invoking `on_unload` and
    /// unloading the OS library) outside any mutex lock.
    #[must_use]
    pub fn unload(&mut self) -> Option<Arc<NativeRuntime>> {
        self.loaded_hook_ran = false;
        self.runtime.take()
    }

    pub fn runtime(&self) -> Option<Arc<NativeRuntime>> {
        self.runtime.clone()
    }

    pub fn call_event(&self, ev_json: &str) -> Result<String, String> {
        let rt = self
            .runtime
            .as_ref()
            .ok_or_else(|| "native plugin is not loaded".to_string())?;
        rt.call_event(ev_json)
    }

    pub fn get_ui_manifest(&self) -> Result<String, String> {
        let rt = self
            .runtime
            .as_ref()
            .ok_or_else(|| "native plugin is not loaded".to_string())?;
        rt.get_ui_manifest()
    }
}

fn resolve_entry_path(folder: &Path, entry: &str) -> PathBuf {
    if entry.is_empty() {
        return folder.join(format!(
            "{}plugin{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        ));
    }
    let lower = entry.to_ascii_lowercase();
    if lower.ends_with(".dll") || lower.ends_with(".so") || lower.ends_with(".dylib") {
        return folder.join(entry);
    }
    let platform_name = format!(
        "{}{}{}",
        std::env::consts::DLL_PREFIX,
        entry,
        std::env::consts::DLL_SUFFIX
    );
    let candidate = folder.join(platform_name);
    if candidate.exists() {
        candidate
    } else {
        folder.join(entry)
    }
}

pub(crate) fn build_host_api(host_state: &Arc<NativeHostState>) -> CtdozHostApi {
    CtdozHostApi {
        abi_version: CTDOZ_PLUGIN_ABI_VERSION,
        host_ctx: Arc::as_ptr(host_state).cast::<c_void>(),
        log: Some(host_log),
        kv_get: Some(host_kv_get),
        kv_set: Some(host_kv_set),
        dispatch_action: Some(host_dispatch_action),
        get_messages: Some(host_get_messages),
        http_request: Some(host_http_request),
        free_str: Some(free_raw_bytes),
    }
}

unsafe fn host_state_from_ctx<'a>(host_ctx: *const c_void) -> Option<&'a NativeHostState> {
    if host_ctx.is_null() {
        return None;
    }
    Some(&*host_ctx.cast::<NativeHostState>())
}

unsafe extern "C" fn host_log(
    host_ctx: *const c_void,
    plugin_id_ptr: *const u8,
    plugin_id_len: usize,
    level_ptr: *const u8,
    level_len: usize,
    msg_ptr: *const u8,
    msg_len: usize,
) {
    let Some(state) = host_state_from_ctx(host_ctx) else {
        return;
    };
    let Some(plugin_id) = str_from_raw(plugin_id_ptr, plugin_id_len) else {
        return;
    };
    let Some(level) = str_from_raw(level_ptr, level_len) else {
        return;
    };
    let Some(msg) = str_from_raw(msg_ptr, msg_len) else {
        return;
    };
    let lvl = if level.trim().is_empty() {
        "info"
    } else {
        level.trim()
    };
    let name = if plugin_id.trim().is_empty() {
        "native"
    } else {
        plugin_id.trim()
    };
    push_log(&state.logs, name, lvl, msg);
}

unsafe extern "C" fn host_kv_get(
    host_ctx: *const c_void,
    plugin_id_ptr: *const u8,
    plugin_id_len: usize,
    key_ptr: *const u8,
    key_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    let Some(state) = host_state_from_ctx(host_ctx) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let Some(plugin_id) = str_from_raw(plugin_id_ptr, plugin_id_len) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let Some(key) = str_from_raw(key_ptr, key_len) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    if plugin_id.is_empty() || key.is_empty() {
        return write_raw_bytes(&[], out_ptr, out_len);
    }
    let dbp = state.db_path.lock().map(|d| d.clone()).unwrap_or_default();
    if dbp.is_empty() {
        return write_raw_bytes(&[], out_ptr, out_len);
    }
    let val = crate::store::MessageStore::open(&dbp)
        .ok()
        .and_then(|s| s.thread_kv_get(PLUGIN_KV_THREAD, &format!("plugin_{plugin_id}__{key}")))
        .unwrap_or_default();
    write_raw_bytes(val.as_bytes(), out_ptr, out_len)
}

unsafe extern "C" fn host_kv_set(
    host_ctx: *const c_void,
    plugin_id_ptr: *const u8,
    plugin_id_len: usize,
    key_ptr: *const u8,
    key_len: usize,
    val_ptr: *const u8,
    val_len: usize,
) -> i32 {
    let Some(state) = host_state_from_ctx(host_ctx) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let Some(plugin_id) = str_from_raw(plugin_id_ptr, plugin_id_len) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let Some(key) = str_from_raw(key_ptr, key_len) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let Some(val) = str_from_raw(val_ptr, val_len) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    if plugin_id.is_empty() || key.is_empty() {
        return CTDOZ_ABI_ERR_INVALID;
    }
    let dbp = state.db_path.lock().map(|d| d.clone()).unwrap_or_default();
    if dbp.is_empty() {
        return CTDOZ_ABI_ERR_INTERNAL;
    }
    match crate::store::MessageStore::open(&dbp) {
        Ok(mut s) => {
            match s.thread_kv_set(PLUGIN_KV_THREAD, &format!("plugin_{plugin_id}__{key}"), val) {
                Ok(()) => CTDOZ_ABI_OK,
                Err(_) => CTDOZ_ABI_ERR_INTERNAL,
            }
        }
        Err(_) => CTDOZ_ABI_ERR_INTERNAL,
    }
}

unsafe extern "C" fn host_dispatch_action(
    host_ctx: *const c_void,
    plugin_id_ptr: *const u8,
    plugin_id_len: usize,
    json_ptr: *const u8,
    json_len: usize,
) -> i32 {
    let Some(state) = host_state_from_ctx(host_ctx) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let Some(raw) = str_from_raw(json_ptr, json_len) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let kind = val.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    if kind == "sticker_pack" {
        let Some(plugin_id) = str_from_raw(plugin_id_ptr, plugin_id_len) else {
            return CTDOZ_ABI_ERR_INVALID;
        };
        let plugin_id = plugin_id.trim();
        if plugin_id.is_empty() {
            return CTDOZ_ABI_ERR_INVALID;
        }
        let allowed = state
            .sticker_permitted_natives
            .lock()
            .map(|perms| perms.contains(plugin_id))
            .unwrap_or(false);
        if !allowed {
            return CTDOZ_ABI_ERR_PERMISSION;
        }
        let pack_val = val.get("pack").unwrap_or(&val);
        return match state.sticker_registry.lock() {
            Ok(mut reg) => {
                if reg.register_pack(plugin_id, pack_val) {
                    CTDOZ_ABI_OK
                } else {
                    CTDOZ_ABI_ERR_INVALID
                }
            }
            Err(_) => CTDOZ_ABI_ERR_INTERNAL,
        };
    }
    let thread_id = val
        .get("thread_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();

    let action = match kind {
        "send" => {
            if thread_id.is_empty() {
                return CTDOZ_ABI_ERR_INVALID;
            }
            let text = val
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return CTDOZ_ABI_ERR_INVALID;
            }
            PluginAction {
                kind: "send".to_string(),
                thread_id: thread_id.to_string(),
                text: text.chars().take(2000).collect(),
                ..Default::default()
            }
        }
        "sticker" => {
            if thread_id.is_empty() {
                return CTDOZ_ABI_ERR_INVALID;
            }
            let sticker_id = val.get("sticker_id").and_then(|v| v.as_u64()).unwrap_or(0);
            let sticker_cate_id = val
                .get("sticker_cate_id")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let sticker_type = val
                .get("sticker_type")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            PluginAction {
                kind: "sticker".to_string(),
                thread_id: thread_id.to_string(),
                sticker_id,
                sticker_cate_id,
                sticker_type,
                ..Default::default()
            }
        }
        "reply" => {
            let reply_to = val
                .get("reply_to_msg_id")
                .or_else(|| val.get("msg_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let text = val
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if thread_id.is_empty() || reply_to.is_empty() || text.is_empty() {
                return CTDOZ_ABI_ERR_INVALID;
            }
            PluginAction {
                kind: "reply".to_string(),
                thread_id: thread_id.to_string(),
                reply_to_msg_id: reply_to.to_string(),
                text: text.chars().take(2000).collect(),
                ..Default::default()
            }
        }
        "react" => {
            let msg_id = val
                .get("reply_to_msg_id")
                .or_else(|| val.get("msg_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let reaction = val
                .get("reaction")
                .or_else(|| val.get("emoji"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if thread_id.is_empty() || msg_id.is_empty() || reaction.is_empty() {
                return CTDOZ_ABI_ERR_INVALID;
            }
            PluginAction {
                kind: "react".to_string(),
                thread_id: thread_id.to_string(),
                reply_to_msg_id: msg_id.to_string(),
                reaction: reaction.to_string(),
                ..Default::default()
            }
        }
        "suppress_notify" => PluginAction {
            kind: "suppress_notify".to_string(),
            thread_id: thread_id.to_string(),
            ..Default::default()
        },
        "reject_call" => {
            let call_id = val
                .get("call_id")
                .or_else(|| val.get("thread_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if call_id.is_empty() {
                return CTDOZ_ABI_ERR_INVALID;
            }
            PluginAction {
                kind: "reject_call".to_string(),
                thread_id: call_id.to_string(),
                ..Default::default()
            }
        }
        "send_busy_reply" => {
            let peer_id = val
                .get("peer_id")
                .or_else(|| val.get("thread_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let text = val
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if peer_id.is_empty() || text.is_empty() {
                return CTDOZ_ABI_ERR_INVALID;
            }
            PluginAction {
                kind: "send_busy_reply".to_string(),
                thread_id: peer_id.to_string(),
                text: text.chars().take(2000).collect(),
                ..Default::default()
            }
        }
        "suppress_call_ring" => PluginAction {
            kind: "suppress_call_ring".to_string(),
            thread_id: thread_id.to_string(),
            ..Default::default()
        },
        _ => return CTDOZ_ABI_ERR_INVALID,
    };

    let scoped_sink = SCOPED_NATIVE_ACTIONS.with(|cell| cell.borrow().clone());
    let target_actions = scoped_sink.as_ref().unwrap_or(&state.actions);
    let Ok(mut outbox) = target_actions.lock() else {
        return CTDOZ_ABI_ERR_INTERNAL;
    };
    if outbox.len() >= MAX_NATIVE_OUTBOX {
        return CTDOZ_ABI_ERR_INTERNAL;
    }
    outbox.push(action);
    CTDOZ_ABI_OK
}

unsafe extern "C" fn host_get_messages(
    host_ctx: *const c_void,
    _plugin_id_ptr: *const u8,
    _plugin_id_len: usize,
    thread_id_ptr: *const u8,
    thread_id_len: usize,
    limit: u32,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    let Some(state) = host_state_from_ctx(host_ctx) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let Some(thread_id) = str_from_raw(thread_id_ptr, thread_id_len) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let lim = limit.clamp(1, 200) as usize;
    let dbp = state.db_path.lock().map(|d| d.clone()).unwrap_or_default();
    let mut rows: Vec<(i64, String, String, String, bool)> = Vec::new();
    if !dbp.is_empty() {
        if let Ok(store) = crate::store::MessageStore::open(&dbp) {
            if let Ok(all) = store.messages_for_all(thread_id) {
                for m in all {
                    rows.push((m.ts, m.msg_id, m.sender_name, m.text, m.is_outgoing));
                }
            }
        }
    }
    rows.sort_by_key(|(ts, _, _, _, _)| *ts);
    let json_rows: Vec<serde_json::Value> = rows
        .into_iter()
        .rev()
        .take(lim)
        .rev()
        .map(|(ts, id, sender, text, outgoing)| {
            serde_json::json!({
                "id": id,
                "sender": sender,
                "text": text,
                "ts": ts,
                "outgoing": outgoing,
            })
        })
        .collect();
    let serialized = serde_json::to_string(&json_rows).unwrap_or_else(|_| "[]".to_string());
    write_raw_bytes(serialized.as_bytes(), out_ptr, out_len)
}

unsafe extern "C" fn host_http_request(
    host_ctx: *const c_void,
    plugin_id_ptr: *const u8,
    plugin_id_len: usize,
    req_json_ptr: *const u8,
    req_json_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    if !out_ptr.is_null() && !out_len.is_null() {
        *out_ptr = std::ptr::null_mut();
        *out_len = 0;
    }
    let Some(state) = host_state_from_ctx(host_ctx) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let Some(plugin_id) = str_from_raw(plugin_id_ptr, plugin_id_len) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    if plugin_id.trim().is_empty() {
        return CTDOZ_ABI_ERR_INVALID;
    }
    let allowed = state
        .net_permitted_natives
        .lock()
        .map(|perms| perms.contains(plugin_id))
        .unwrap_or(false);
    if !allowed {
        return CTDOZ_ABI_ERR_PERMISSION;
    }
    let Some(req_raw) = str_from_raw(req_json_ptr, req_json_len) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let Ok(req) = serde_json::from_str::<serde_json::Value>(req_raw) else {
        return CTDOZ_ABI_ERR_INVALID;
    };
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("GET");
    let url = req.get("url").and_then(|v| v.as_str()).unwrap_or("");
    if url.trim().is_empty() {
        return CTDOZ_ABI_ERR_INVALID;
    }
    let body = req.get("body").and_then(|v| v.as_str());
    let headers_json = match req.get("headers") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(v) if v.is_object() => v.to_string(),
        _ => String::new(),
    };
    let local_api_port = state.local_api_port.lock().ok().and_then(|p| *p);
    match crate::plugins::http_request_guarded(method, url, body, &headers_json, local_api_port) {
        Ok((status, resp_body)) => {
            let serialized = serde_json::json!({
                "status": status,
                "body": resp_body,
            })
            .to_string();
            write_raw_bytes(serialized.as_bytes(), out_ptr, out_len)
        }
        Err(e) => {
            push_log(&state.logs, plugin_id, "error", &e);
            if e.contains("blocked") || e.contains("only http and https") {
                CTDOZ_ABI_ERR_PERMISSION
            } else {
                CTDOZ_ABI_ERR_INTERNAL
            }
        }
    }
}

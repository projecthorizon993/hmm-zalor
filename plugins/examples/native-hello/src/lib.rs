//! Example C-ABI v1 native plugin for `ctdozlite`.

use std::ffi::c_void;

const ABI_VERSION: u32 = 1;
const PLUGIN_ID: &str = "native-hello";

#[repr(C)]
#[derive(Copy, Clone)]
pub struct CtdozHostApi {
    pub abi_version: u32,
    pub host_ctx: *const c_void,
    pub log: Option<
        unsafe extern "C" fn(
            host_ctx: *const c_void,
            plugin_id_ptr: *const u8,
            plugin_id_len: usize,
            level_ptr: *const u8,
            level_len: usize,
            msg_ptr: *const u8,
            msg_len: usize,
        ),
    >,
    pub kv_get: Option<
        unsafe extern "C" fn(
            host_ctx: *const c_void,
            plugin_id_ptr: *const u8,
            plugin_id_len: usize,
            key_ptr: *const u8,
            key_len: usize,
            out_ptr: *mut *mut u8,
            out_len: *mut usize,
        ) -> i32,
    >,
    pub kv_set: Option<
        unsafe extern "C" fn(
            host_ctx: *const c_void,
            plugin_id_ptr: *const u8,
            plugin_id_len: usize,
            key_ptr: *const u8,
            key_len: usize,
            val_ptr: *const u8,
            val_len: usize,
        ) -> i32,
    >,
    pub dispatch_action: Option<
        unsafe extern "C" fn(
            host_ctx: *const c_void,
            plugin_id_ptr: *const u8,
            plugin_id_len: usize,
            json_ptr: *const u8,
            json_len: usize,
        ) -> i32,
    >,
    pub get_messages: Option<
        unsafe extern "C" fn(
            host_ctx: *const c_void,
            plugin_id_ptr: *const u8,
            plugin_id_len: usize,
            thread_id_ptr: *const u8,
            thread_id_len: usize,
            limit: u32,
            out_ptr: *mut *mut u8,
            out_len: *mut usize,
        ) -> i32,
    >,
    pub http_request: Option<
        unsafe extern "C" fn(
            host_ctx: *const c_void,
            plugin_id_ptr: *const u8,
            plugin_id_len: usize,
            req_json_ptr: *const u8,
            req_json_len: usize,
            out_ptr: *mut *mut u8,
            out_len: *mut usize,
        ) -> i32,
    >,
    pub free_str: Option<unsafe extern "C" fn(ptr: *mut u8, len: usize)>,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct CtdozPluginVTable {
    pub abi_version: u32,
    pub plugin_ctx: *mut c_void,
    pub on_load: Option<unsafe extern "C" fn(ctx: *mut c_void) -> i32>,
    pub on_unload: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
    pub on_event: Option<
        unsafe extern "C" fn(
            ctx: *mut c_void,
            event_json_ptr: *const u8,
            event_json_len: usize,
            out_ptr: *mut *mut u8,
            out_len: *mut usize,
        ) -> i32,
    >,
    pub get_ui_manifest: Option<
        unsafe extern "C" fn(ctx: *mut c_void, out_ptr: *mut *mut u8, out_len: *mut usize) -> i32,
    >,
    pub free_str: Option<unsafe extern "C" fn(ptr: *mut u8, len: usize)>,
}

#[repr(C)]
struct PluginInstance {
    vtable: CtdozPluginVTable,
    host: CtdozHostApi,
}

unsafe fn host_log(host: &CtdozHostApi, level: &str, msg: &str) {
    if let Some(f) = host.log {
        f(
            host.host_ctx,
            PLUGIN_ID.as_ptr(),
            PLUGIN_ID.len(),
            level.as_ptr(),
            level.len(),
            msg.as_ptr(),
            msg.len(),
        );
    }
}

fn extract_json_str<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":\"");
    let start = json.find(&needle)? + needle.len();
    let rest = &json[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn extract_json_bool(json: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\":");
    let start = json.find(&needle)? + needle.len();
    let rest = json[start..].trim_start();
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

unsafe extern "C" fn on_load(ctx: *mut c_void) -> i32 {
    if ctx.is_null() {
        return -1;
    }
    let inst = &*ctx.cast::<PluginInstance>();
    host_log(&inst.host, "info", "native-hello loaded");
    if let Some(kv_set) = inst.host.kv_set {
        let key = "loaded";
        let val = "1";
        let _ = kv_set(
            inst.host.host_ctx,
            PLUGIN_ID.as_ptr(),
            PLUGIN_ID.len(),
            key.as_ptr(),
            key.len(),
            val.as_ptr(),
            val.len(),
        );
    }
    0
}

unsafe extern "C" fn on_unload(ctx: *mut c_void) {
    if !ctx.is_null() {
        drop(Box::from_raw(ctx.cast::<PluginInstance>()));
    }
}

unsafe extern "C" fn on_event(
    ctx: *mut c_void,
    event_json_ptr: *const u8,
    event_json_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    if ctx.is_null() || event_json_ptr.is_null() {
        return -1;
    }
    if !out_ptr.is_null() && !out_len.is_null() {
        *out_ptr = std::ptr::null_mut();
        *out_len = 0;
    }
    let inst = &*ctx.cast::<PluginInstance>();
    let bytes = std::slice::from_raw_parts(event_json_ptr, event_json_len);
    let Ok(ev_json) = std::str::from_utf8(bytes) else {
        return -1;
    };

    let kind = extract_json_str(ev_json, "kind").unwrap_or("");
    let outgoing = extract_json_bool(ev_json, "outgoing").unwrap_or(false);
    if kind == "message" && !outgoing {
        if let Some(thread_id) = extract_json_str(ev_json, "thread_id") {
            host_log(&inst.host, "info", "native-hello saw incoming message");
            if let Some(dispatch) = inst.host.dispatch_action {
                let action_json = format!(
                    "{{\"kind\":\"send\",\"thread_id\":\"{thread_id}\",\"text\":\"hello from native\"}}"
                );
                let _ = dispatch(
                    inst.host.host_ctx,
                    PLUGIN_ID.as_ptr(),
                    PLUGIN_ID.len(),
                    action_json.as_ptr(),
                    action_json.len(),
                );
            }
        }
    }
    0
}

unsafe extern "C" fn free_str(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    let slice = std::ptr::slice_from_raw_parts_mut(ptr, len);
    drop(Box::from_raw(slice));
}

#[no_mangle]
pub unsafe extern "C" fn ctdoz_plugin_init(
    host: *const CtdozHostApi,
    host_abi_version: u32,
) -> *const CtdozPluginVTable {
    if host.is_null() || host_abi_version != ABI_VERSION {
        return std::ptr::null();
    }
    let inst = Box::into_raw(Box::new(PluginInstance {
        vtable: CtdozPluginVTable {
            abi_version: ABI_VERSION,
            plugin_ctx: std::ptr::null_mut(),
            on_load: Some(on_load),
            on_unload: Some(on_unload),
            on_event: Some(on_event),
            get_ui_manifest: None,
            free_str: Some(free_str),
        },
        host: *host,
    }));
    (*inst).vtable.plugin_ctx = inst.cast::<c_void>();
    &(*inst).vtable
}

//! Stable C-ABI v1 contract between `ctdozlite` and native dynamic library plugins.
//!
//! All strings and JSON payloads cross the ABI boundary as `(ptr: *const u8, len: usize)`
//! UTF-8 byte slices. Buffers allocated by the host must be freed via `CtdozHostApi::free_str`,
//! and buffers allocated by the plugin must be freed via `CtdozPluginVTable::free_str`.

use std::ffi::c_void;

/// Current C-ABI version expected by the host and returned by `ctdoz_plugin_init`.
pub const CTDOZ_PLUGIN_ABI_VERSION: u32 = 1;

/// Symbol name exported by every native plugin dynamic library.
pub const CTDOZ_PLUGIN_INIT_SYMBOL: &str = "ctdoz_plugin_init";

/// Status code returned on success by C-ABI functions.
pub const CTDOZ_ABI_OK: i32 = 0;

/// Status code returned when a pointer, length, or UTF-8 payload is invalid.
pub const CTDOZ_ABI_ERR_INVALID: i32 = -1;

/// Status code returned when the plugin lacks the required permission.
pub const CTDOZ_ABI_ERR_PERMISSION: i32 = -2;

/// Status code returned when an internal host/storage operation fails.
pub const CTDOZ_ABI_ERR_INTERNAL: i32 = -4;

/// Host function table passed to `ctdoz_plugin_init`.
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

/// Plugin function table returned by `ctdoz_plugin_init`.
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

/// Entrypoint signature exported by native plugin libraries.
pub type CtdozPluginInitFn = unsafe extern "C" fn(
    host: *const CtdozHostApi,
    host_abi_version: u32,
) -> *const CtdozPluginVTable;

/// Read a UTF-8 string slice from an FFI `(ptr, len)` pair.
///
/// # Safety
/// If `ptr` is non-null, `ptr` must be valid for reads of `len` bytes for `'a`.
pub(crate) unsafe fn str_from_raw<'a>(ptr: *const u8, len: usize) -> Option<&'a str> {
    if ptr.is_null() {
        return if len == 0 { Some("") } else { None };
    }
    let bytes = std::slice::from_raw_parts(ptr, len);
    std::str::from_utf8(bytes).ok()
}

/// Allocate a host-owned UTF-8 byte buffer into `out_ptr`/`out_len`, to be freed by `free_raw_bytes`.
///
/// # Safety
/// `out_ptr` and `out_len` must be valid, non-null, writable pointers.
pub(crate) unsafe fn write_raw_bytes(
    bytes: &[u8],
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> i32 {
    if out_ptr.is_null() || out_len.is_null() {
        return CTDOZ_ABI_ERR_INVALID;
    }
    if bytes.is_empty() {
        *out_ptr = std::ptr::null_mut();
        *out_len = 0;
        return CTDOZ_ABI_OK;
    }
    let boxed: Box<[u8]> = bytes.to_vec().into_boxed_slice();
    let len = boxed.len();
    let ptr = Box::into_raw(boxed) as *mut u8;
    *out_ptr = ptr;
    *out_len = len;
    CTDOZ_ABI_OK
}

/// Free a buffer previously allocated by `write_raw_bytes`.
///
/// # Safety
/// `(ptr, len)` must have been returned by `write_raw_bytes` and not yet freed.
pub(crate) unsafe extern "C" fn free_raw_bytes(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    let slice = std::ptr::slice_from_raw_parts_mut(ptr, len);
    drop(Box::from_raw(slice));
}

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use zalo_rust::chat::{ChatMessage, Thread};
use zalo_rust::plugins::{PluginBus, PluginEvent};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn sandbox() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "ctdo-native-plugins-test-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

fn platform_lib_name(stem: &str) -> String {
    format!(
        "{}{}{}",
        std::env::consts::DLL_PREFIX,
        stem,
        std::env::consts::DLL_SUFFIX
    )
}

fn compile_cdylib(src: &Path, out: &Path) {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc)
        .arg("--edition")
        .arg("2021")
        .arg("--crate-type")
        .arg("cdylib")
        .arg(src)
        .arg("-o")
        .arg(out)
        .output()
        .expect("invoke rustc for test cdylib");
    assert!(
        output.status.success(),
        "rustc failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn thread() -> Thread {
    Thread {
        id: "t1".into(),
        name: "Nhom test".into(),
        is_group: true,
        ..Default::default()
    }
}

fn incoming_msg() -> ChatMessage {
    ChatMessage {
        id: "m1".into(),
        sender: "Alice".into(),
        text: "hello native".into(),
        ts: 1_234_567_890,
        is_outgoing: false,
        ..Default::default()
    }
}

#[test]
fn native_library_not_loaded_until_enabled() {
    let dir = sandbox();
    let plugin_dir = dir.join("native").join("demo");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
  "id": "demo",
  "name": "Demo Native",
  "version": "1.0.0",
  "entry": "does_not_exist_yet",
  "abi_version": 1,
  "description": "Deferred native plugin",
  "permissions": ["messages"]
}"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();
    let snap = bus.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].name, "demo");
    assert_eq!(snap[0].kind, "native");
    assert!(!snap[0].enabled);
    assert!(!snap[0].error_disabled);
    assert!(snap[0].last_error.is_empty());

    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    assert!(bus.drain_actions().is_empty());

    drop(bus);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn native_rejects_bad_abi_and_null_vtable() {
    let dir = sandbox();

    let bad_abi_dir = dir.join("native").join("bad-abi");
    fs::create_dir_all(&bad_abi_dir).unwrap();
    let bad_abi_src = dir.join("bad_abi.rs");
    fs::write(
        &bad_abi_src,
        r#"
use std::ffi::c_void;

#[repr(C)]
pub struct VTable {
    pub abi_version: u32,
    pub plugin_ctx: *mut c_void,
    pub on_load: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    pub on_unload: Option<unsafe extern "C" fn(*mut c_void)>,
    pub on_event: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut *mut u8, *mut usize) -> i32>,
    pub get_ui_manifest: Option<unsafe extern "C" fn(*mut c_void, *mut *mut u8, *mut usize) -> i32>,
    pub free_str: Option<unsafe extern "C" fn(*mut u8, usize)>,
}

unsafe impl Sync for VTable {}

static BAD: VTable = VTable {
    abi_version: 99,
    plugin_ctx: std::ptr::null_mut(),
    on_load: None,
    on_unload: None,
    on_event: None,
    get_ui_manifest: None,
    free_str: None,
};

#[no_mangle]
pub unsafe extern "C" fn ctdoz_plugin_init(_host: *const c_void, _ver: u32) -> *const VTable {
    &BAD
}
"#,
    )
    .unwrap();
    compile_cdylib(
        &bad_abi_src,
        &bad_abi_dir.join(platform_lib_name("bad_abi")),
    );
    fs::write(
        bad_abi_dir.join("plugin.json"),
        r#"{
  "id": "bad-abi",
  "version": "0.1.0",
  "entry": "bad_abi",
  "abi_version": 1
}"#,
    )
    .unwrap();

    let null_vt_dir = dir.join("native").join("null-vtable");
    fs::create_dir_all(&null_vt_dir).unwrap();
    let null_vt_src = dir.join("null_vt.rs");
    fs::write(
        &null_vt_src,
        r#"
use std::ffi::c_void;

#[repr(C)]
pub struct VTable {
    pub abi_version: u32,
    pub plugin_ctx: *mut c_void,
    pub on_load: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    pub on_unload: Option<unsafe extern "C" fn(*mut c_void)>,
    pub on_event: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut *mut u8, *mut usize) -> i32>,
    pub get_ui_manifest: Option<unsafe extern "C" fn(*mut c_void, *mut *mut u8, *mut usize) -> i32>,
    pub free_str: Option<unsafe extern "C" fn(*mut u8, usize)>,
}

unsafe impl Sync for VTable {}

static NULL_EVENT: VTable = VTable {
    abi_version: 1,
    plugin_ctx: std::ptr::null_mut(),
    on_load: None,
    on_unload: None,
    on_event: None,
    get_ui_manifest: None,
    free_str: None,
};

#[no_mangle]
pub unsafe extern "C" fn ctdoz_plugin_init(_host: *const c_void, _ver: u32) -> *const VTable {
    &NULL_EVENT
}
"#,
    )
    .unwrap();
    compile_cdylib(
        &null_vt_src,
        &null_vt_dir.join(platform_lib_name("null_vt")),
    );
    fs::write(
        null_vt_dir.join("plugin.json"),
        r#"{
  "id": "null-vtable",
  "version": "0.1.0",
  "entry": "null_vt",
  "abi_version": 1
}"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();

    let err_abi = bus.set_plugin_enabled("bad-abi", true).unwrap_err();
    assert!(err_abi.contains("ABI"), "unexpected error: {err_abi}");

    let err_null = bus.set_plugin_enabled("null-vtable", true).unwrap_err();
    assert!(
        err_null.contains("on_event"),
        "unexpected error: {err_null}"
    );

    let snap = bus.snapshot();
    let bad = snap.iter().find(|p| p.name == "bad-abi").unwrap();
    assert!(!bad.enabled);
    assert!(bad.error_disabled);
    assert!(bad.last_error.contains("ABI"));

    let nullp = snap.iter().find(|p| p.name == "null-vtable").unwrap();
    assert!(!nullp.enabled);
    assert!(nullp.error_disabled);
    assert!(nullp.last_error.contains("on_event"));

    drop(bus);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn native_hello_roundtrip_event_and_kv() {
    let dir = sandbox();
    let db = dir.join("acc_history.db");
    let plugin_dir = dir.join("native").join("native-hello");
    fs::create_dir_all(&plugin_dir).unwrap();

    let example_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("plugins")
        .join("examples")
        .join("native-hello");
    compile_cdylib(
        &example_root.join("src").join("lib.rs"),
        &plugin_dir.join(platform_lib_name("native_hello")),
    );
    fs::copy(
        example_root.join("plugin.json"),
        plugin_dir.join("plugin.json"),
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), db.to_string_lossy().to_string());
    bus.load_all();
    let snap = bus.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].name, "native-hello");
    assert_eq!(snap[0].kind, "native");
    assert!(!snap[0].enabled);

    bus.set_plugin_enabled("native-hello", true).unwrap();
    assert!(bus.snapshot()[0].enabled);

    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    let actions = bus.drain_actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].kind, "send");
    assert_eq!(actions[0].thread_id, "t1");
    assert_eq!(actions[0].text, "hello from native");

    let logs = bus.recent_logs(20);
    assert!(
        logs.iter().any(|l| l.contains("native-hello")),
        "expected native-hello log, got: {logs:?}"
    );

    let store = zalo_rust::store::MessageStore::open(&db.to_string_lossy()).unwrap();
    assert_eq!(
        store
            .thread_kv_get("__plugins__", "plugin_native-hello__loaded")
            .as_deref(),
        Some("1")
    );

    bus.set_plugin_enabled("native-hello", false).unwrap();
    assert!(!bus.snapshot()[0].enabled);

    drop(bus);
    let _ = fs::remove_dir_all(&dir);
}

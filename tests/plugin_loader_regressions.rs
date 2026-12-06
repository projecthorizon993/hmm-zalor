use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use zalo_rust::chat::{ChatMessage, Thread};
use zalo_rust::plugins::{PluginBus, PluginEvent};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn sandbox() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "ctdo-plugins-test-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&path).unwrap();
    path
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
        text: "hello plugin".into(),
        ts: 1_234_567_890,
        is_outgoing: false,
        ..Default::default()
    }
}

#[test]
fn loads_manifest_and_dispatches_actions() {
    let dir = sandbox();
    fs::write(
        dir.join("auto.rhai"),
        r#"# @plugin name=demo version=1.2.3
if ev["kind"] == "message" && !ev["outgoing"] {
    send_text(ev["thread_id"], `hi ${ev["sender"]}`);
    log("fired");
}
"#,
    )
    .unwrap();
    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();
    let snap = bus.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].name, "demo");
    assert_eq!(snap[0].version, "1.2.3");
    assert!(snap[0].enabled);

    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    let actions = bus.drain_actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].kind, "send");
    assert_eq!(actions[0].thread_id, "t1");
    assert_eq!(actions[0].text, "hi Alice");
    assert!(bus.recent_logs(10).iter().any(|l| l.contains("fired")));

    let mut outgoing = incoming_msg();
    outgoing.is_outgoing = true;
    bus.emit(&PluginEvent::message(&thread(), &outgoing));
    assert!(bus.drain_actions().is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn failing_plugin_is_disabled_after_repeated_errors() {
    let dir = sandbox();
    fs::write(dir.join("bad.rhai"), "let x = 1 / 0;\n").unwrap();
    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();
    for _ in 0..3 {
        bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    }
    let snap = bus.snapshot();
    assert_eq!(snap.len(), 1);
    assert!(!snap[0].enabled);
    assert!(snap[0].errors >= 3);
    assert!(!snap[0].last_error.is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reload_picks_up_changed_file() {
    let dir = sandbox();
    let p = dir.join("p.rhai");
    fs::write(&p, "send_text(ev[\"thread_id\"], \"v1\");\n").unwrap();
    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();
    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    assert_eq!(bus.drain_actions()[0].text, "v1");

    std::thread::sleep(std::time::Duration::from_millis(50));
    fs::write(&p, "send_text(ev[\"thread_id\"], \"v2\");\n").unwrap();
    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    assert_eq!(bus.drain_actions()[0].text, "v2");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn kv_roundtrip_uses_account_db() {
    let dir = sandbox();
    let db = dir.join("acc_history.db");
    fs::write(
        dir.join("kv.rhai"),
        r#"if kv_get("seen") == "" {
    kv_set("seen", "1");
    send_text(ev["thread_id"], "first");
} else {
    send_text(ev["thread_id"], "again");
}
"#,
    )
    .unwrap();
    let bus = PluginBus::new(dir.clone(), db.to_string_lossy().to_string());
    bus.load_all();
    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    assert_eq!(bus.drain_actions()[0].text, "first");
    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    assert_eq!(bus.drain_actions()[0].text, "again");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn manifest_defaults_and_disable_flag() {
    let dir = sandbox();
    fs::write(dir.join("myplug.rhai"), "# @plugin enabled=false\n").unwrap();
    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();
    let snap = bus.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].name, "myplug");
    assert!(!snap[0].enabled);
    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    assert!(bus.drain_actions().is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ast_lifecycle_routes_handlers_and_returns_structured_values() {
    let dir = sandbox();
    let db = dir.join("acc_history.db");
    fs::write(
        dir.join("lifecycle.rhai"),
        r#"# @plugin name=lifecycle version=2.0.0 permissions=messages,calls description="Lifecycle test"
fn on_load() {
    let n = kv_get("loads");
    if n == "" {
        kv_set("loads", "1");
    } else {
        kv_set("loads", `${n}+1`);
    }
}
fn on_message(ev) {
    send_text(ev["thread_id"], `msg:${ev["text"]}`);
}
fn on_send(ev) {
    #{ action: "modify", text: "edited" }
}
"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), db.to_string_lossy().to_string());
    bus.load_all();
    let snap = bus.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].kind, "rhai");
    assert_eq!(snap[0].description, "Lifecycle test");
    assert_eq!(snap[0].permissions, vec!["messages", "calls"]);

    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    let actions = bus.drain_actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].text, "msg:hello plugin");

    let send_ev = PluginEvent {
        kind: "send".into(),
        thread_id: "t1".into(),
        text: "original".into(),
        ..Default::default()
    };
    let results = bus.emit_with_result(&send_ev);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, "lifecycle");
    assert_eq!(results[0].1["action"], "modify");
    assert_eq!(results[0].1["text"], "edited");

    let store = zalo_rust::store::MessageStore::open(&db.to_string_lossy()).unwrap();
    assert_eq!(
        store
            .thread_kv_get("__plugins__", "plugin_lifecycle__loads")
            .as_deref(),
        Some("1")
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn legacy_rhai_ignores_non_message_events() {
    let dir = sandbox();
    fs::write(
        dir.join("legacy.rhai"),
        "send_text(ev[\"thread_id\"], \"ran\");\n",
    )
    .unwrap();
    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();

    let call_ev = PluginEvent {
        kind: "call".into(),
        thread_id: "t1".into(),
        ..Default::default()
    };
    bus.emit(&call_ev);
    assert!(bus.drain_actions().is_empty());

    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    let actions = bus.drain_actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].text, "ran");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn global_state_persists_enable_toggle_across_bus_restarts() {
    let dir = sandbox();
    fs::write(dir.join("demo.rhai"), "# @plugin name=demo\n").unwrap();
    {
        let bus = PluginBus::new(dir.clone(), String::new());
        bus.load_all();
        assert!(bus.snapshot()[0].enabled);
        bus.set_plugin_enabled("demo", false).unwrap();
        assert!(!bus.snapshot()[0].enabled);
    }
    let bus2 = PluginBus::new(dir.clone(), String::new());
    bus2.load_all();
    assert!(!bus2.snapshot()[0].enabled);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn snapshot_exposes_kind_permissions_and_logs_for_gui() {
    let dir = sandbox();
    fs::write(
        dir.join("ui_demo.rhai"),
        r#"# @plugin name=ui_demo version=1.4.0 permissions=messages,storage description="Demo plugin for GUI"
fn on_message(ev) {
    log("gui-visible-log");
}
"#,
    )
    .unwrap();
    fs::write(dir.join("broken.rhai"), "let x = 1 / 0;\n").unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();
    for _ in 0..3 {
        bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    }

    let snap = bus.snapshot();
    let demo = snap
        .iter()
        .find(|p| p.name == "ui_demo")
        .expect("ui_demo in snapshot");
    assert_eq!(demo.kind, "rhai");
    assert_eq!(demo.version, "1.4.0");
    assert_eq!(demo.description, "Demo plugin for GUI");
    assert_eq!(demo.permissions, vec!["messages", "storage"]);
    assert!(demo.enabled);
    assert!(!demo.error_disabled);
    assert_eq!(demo.runs, 3);
    assert_eq!(demo.errors, 0);
    assert!(demo.last_error.is_empty());

    let broken = snap
        .iter()
        .find(|p| p.name == "broken")
        .expect("broken in snapshot");
    assert!(!broken.enabled);
    assert!(broken.error_disabled);
    assert!(broken.errors >= 3);
    assert!(!broken.last_error.is_empty());

    let logs = bus.recent_logs(100);
    assert!(logs.iter().any(|l| l.contains("gui-visible-log")));
    assert_eq!(bus.recent_logs(1).len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

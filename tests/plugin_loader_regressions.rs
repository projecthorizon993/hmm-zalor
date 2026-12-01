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

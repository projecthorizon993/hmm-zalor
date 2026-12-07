use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use zalo_rust::chat::{ChatMessage, Thread};
use zalo_rust::plugins::{PluginBus, PluginEvent, SendHookResult};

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
        r#"# @plugin name=ui_demo version=1.4.0 permissions=messages,ui description="Demo plugin for GUI"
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
    assert_eq!(demo.permissions, vec!["messages", "ui"]);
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

#[test]
fn on_send_pipeline_modifies_and_cancels_in_id_order() {
    let dir = sandbox();
    fs::write(
        dir.join("a.rhai"),
        r#"# @plugin name=a permissions=messages
fn on_send(ev) {
    if ev["text"] == "hi" {
        return #{ action: "modify", text: "hi!" };
    }
    #{ action: "allow" }
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("b.rhai"),
        r#"# @plugin name=b permissions=messages
fn on_send(ev) {
    if ev["text"] == "hi!" {
        return #{ action: "modify", text: ev["text"] + "?" };
    }
    if ev["text"].contains("block") {
        return #{ action: "cancel", reason: "blocked" };
    }
    #{ action: "allow" }
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("c_no_perm.rhai"),
        r#"# @plugin name=c_no_perm permissions=calls
fn on_send(ev) {
    return #{ action: "cancel", reason: "should-be-skipped" };
}
"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();

    assert_eq!(
        bus.run_on_send("t1", "hi", false),
        SendHookResult::Allow("hi!?".to_string())
    );
    assert_eq!(
        bus.run_on_send("t1", "please block this", false),
        SendHookResult::Cancel("blocked".to_string())
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn on_send_skips_plugin_and_auto_sends() {
    let dir = sandbox();
    fs::write(
        dir.join("auto.rhai"),
        r#"# @plugin name=auto permissions=messages
fn on_message(ev) {
    send_text(ev["thread_id"], "auto-reply");
    reply_text(ev["thread_id"], ev["msg_id"], "quoted-reply");
    react_msg(ev["thread_id"], ev["msg_id"], "like");
    suppress_notify();
}
fn on_send(ev) {
    return #{ action: "cancel", reason: "user-only" };
}
"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();

    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    let actions = bus.drain_actions();
    assert_eq!(actions.len(), 4);
    assert_eq!(actions[0].kind, "send");
    assert_eq!(actions[0].text, "auto-reply");
    assert_eq!(actions[1].kind, "reply");
    assert_eq!(actions[1].reply_to_msg_id, "m1");
    assert_eq!(actions[1].text, "quoted-reply");
    assert_eq!(actions[2].kind, "react");
    assert_eq!(actions[2].reply_to_msg_id, "m1");
    assert_eq!(actions[2].reaction, "like");
    assert_eq!(actions[3].kind, "suppress_notify");

    assert_eq!(
        bus.run_on_send("t1", "user msg", false),
        SendHookResult::Cancel("user-only".to_string())
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slash_command_first_wins_and_dispatches_action() {
    let dir = sandbox();
    fs::write(
        dir.join("a.rhai"),
        r#"# @plugin name=a permissions=messages
fn on_load() {
    register_command("/ping");
}
fn on_command(ev) {
    send_text(ev["thread_id"], `pong:${ev["args"]}`);
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("b.rhai"),
        r#"# @plugin name=b permissions=messages
fn on_load() {
    register_command("ping");
}
fn on_command(ev) {
    send_text(ev["thread_id"], "wrong-owner");
}
"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();

    assert!(bus.has_command("ping"));
    assert!(bus.has_command("/ping"));
    assert!(!bus.has_command("unknown"));

    let logs = bus.recent_logs(50);
    assert!(
        logs.iter()
            .any(|l| l.contains("[b]") && l.contains("warn:") && l.contains("already registered")),
        "expected conflict warning in logs: {logs:?}"
    );

    bus.run_command("t1", "/ping", "hello", false);
    let actions = bus.drain_actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].kind, "send");
    assert_eq!(actions[0].thread_id, "t1");
    assert_eq!(actions[0].text, "pong:hello");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn call_hook_auto_rejects_and_sends_busy_reply() {
    let dir = sandbox();
    fs::write(
        dir.join("caller_guard.rhai"),
        r#"# @plugin name=caller_guard permissions=calls,messages
fn on_call(ev) {
    if ev["call_state"] == "incoming" {
        reject_call(ev["call_id"]);
        send_busy_reply(ev["peer_id"], "Busy right now");
        suppress_call_ring();
    }
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("msg_only.rhai"),
        r#"# @plugin name=msg_only permissions=messages
fn on_message(ev) {
    suppress_notify();
}
fn on_call(ev) {
    send_text(ev["peer_id"], "should-not-run");
}
"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();

    // Enqueue a message action into the shared bus queue first.
    bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));

    // emit_and_collect_actions must return only the call hook's actions and leave
    // the shared message action queue untouched.
    let actions = bus.emit_and_collect_actions(&PluginEvent::call(
        "incoming",
        "call-42",
        "u100",
        "Alice",
        true,
        0,
    ));
    assert_eq!(actions.len(), 3);
    assert_eq!(actions[0].kind, "reject_call");
    assert_eq!(actions[0].thread_id, "call-42");
    assert_eq!(actions[1].kind, "send_busy_reply");
    assert_eq!(actions[1].thread_id, "u100");
    assert_eq!(actions[1].text, "Busy right now");
    assert_eq!(actions[2].kind, "suppress_call_ring");

    let shared = bus.drain_actions();
    assert_eq!(shared.len(), 1);
    assert_eq!(shared[0].kind, "suppress_notify");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ui_contributions_require_ui_permission_and_dispatch_click() {
    let dir = sandbox();
    fs::write(
        dir.join("ui_plugin.rhai"),
        r##"# @plugin name=ui_plugin permissions=ui,messages
fn on_load() {
    register_ui(#{
        badges: [#{ target: "thread", target_id: "t1", text: "VIP", color: "#2563EB" }],
        quick_actions: [#{ id: "summarize", label: "Tom tat", tooltip: "Tom tat thread" }],
        settings: [#{ key: "lang", label: "Ngon ngu", kind: "text", default_value: "vi" }],
        theme_override: #{ primary_hex: "#1D4ED8", accent_hex: "#10B981" }
    });
    set_banner("b1", "Thong bao UI", "info");
}
fn on_ui_action(ev) {
    if ev["action_id"] == "summarize" {
        send_text(ev["thread_id"], `summary:${ev["thread_id"]}`);
        show_toast("Da tom tat");
    }
}
"##,
    )
    .unwrap();
    fs::write(
        dir.join("no_ui_perm.rhai"),
        r#"# @plugin name=no_ui_perm permissions=messages
fn on_load() {
    register_ui(#{
        badges: [#{ target: "thread", target_id: "t1", text: "IGNORED" }],
        quick_actions: [#{ id: "blocked", label: "Blocked" }]
    });
    set_banner("b2", "Ignored banner", "warn");
}
"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();

    let ui = bus.ui_snapshot();
    assert_eq!(ui.badges.len(), 1);
    assert_eq!(ui.badges[0].plugin_name, "ui_plugin");
    assert_eq!(ui.badges[0].text, "VIP");
    assert_eq!(ui.quick_actions.len(), 1);
    assert_eq!(ui.quick_actions[0].id, "summarize");
    assert_eq!(ui.banners.len(), 1);
    assert_eq!(ui.banners[0].id, "b1");
    assert_eq!(ui.settings_schemas.len(), 1);
    assert_eq!(ui.settings_schemas[0].fields[0].key, "lang");
    assert_eq!(
        ui.theme_override.as_ref().map(|t| t.primary_hex.as_str()),
        Some("#1D4ED8")
    );

    bus.emit_ui_action("ui_plugin", "summarize", "t1");
    let actions = bus.drain_actions();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].kind, "send");
    assert_eq!(actions[0].thread_id, "t1");
    assert_eq!(actions[0].text, "summary:t1");
    assert_eq!(actions[1].kind, "toast");
    assert_eq!(actions[1].text, "Da tom tat");

    bus.set_plugin_enabled("ui_plugin", false).unwrap();
    let ui_disabled = bus.ui_snapshot();
    assert!(ui_disabled.badges.is_empty());
    assert!(ui_disabled.quick_actions.is_empty());
    assert!(ui_disabled.banners.is_empty());

    bus.set_plugin_enabled("ui_plugin", true).unwrap();
    let ui_reenabled = bus.ui_snapshot();
    assert_eq!(ui_reenabled.badges.len(), 1);
    assert_eq!(ui_reenabled.quick_actions.len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sticker_source_registers_zalo_and_custom_packs() {
    let dir = sandbox();
    fs::write(
        dir.join("stk_ok.rhai"),
        r#"# @plugin name=stk_ok version=1.0.0 permissions=stickers
fn on_load() {
    register_sticker_pack(#{
        id: "zalo_custom",
        name: "Zalo Custom",
        cate_id: 77701,
        sticker_type: 7,
        thumbnail_template: "https://example.com/{cate_id}/{sticker_id}.png",
        items: [
            #{ id: "s1", sticker_id: 1001, label: "Wave" }
        ]
    });
    register_sticker_pack(#{
        id: "img_pack",
        name: "Meme Pack",
        items: [
            #{
                id: "m1",
                thumb_url: "https://example.com/memes/m1_thumb.png",
                media_url: "https://example.com/memes/m1.gif",
                label: "Meme 1"
            }
        ]
    });
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("stk_denied.rhai"),
        r#"# @plugin name=stk_denied version=1.0.0 permissions=messages
fn on_load() {
    register_sticker_pack(#{
        id: "blocked",
        name: "Blocked Pack",
        cate_id: 88801,
        thumbnail_template: "https://blocked.example/{cate_id}/{sticker_id}.png",
        items: [#{ id: "b1", sticker_id: 2001, label: "No" }]
    });
}
"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();

    let packs = bus.sticker_packs();
    assert_eq!(packs.len(), 2);
    assert!(packs.iter().all(|p| p.plugin_name == "stk_ok"));
    assert_eq!(packs[0].id, "zalo_custom");
    assert_eq!(packs[0].items.len(), 1);
    assert_eq!(packs[0].items[0].sticker_id, Some(1001));
    assert_eq!(packs[1].id, "img_pack");
    assert_eq!(packs[1].items[0].sticker_id, None);
    assert_eq!(
        packs[1].items[0].media_url,
        "https://example.com/memes/m1.gif"
    );

    assert_eq!(
        bus.resolve_sticker_url(77701, 1001).as_deref(),
        Some("https://example.com/77701/1001.png")
    );
    assert_eq!(
        bus.resolve_sticker_url(77701, 9999).as_deref(),
        Some("https://example.com/77701/9999.png")
    );
    assert_eq!(bus.resolve_sticker_url(88801, 2001), None);

    bus.set_plugin_enabled("stk_ok", false).unwrap();
    assert!(bus.sticker_packs().is_empty());
    assert_eq!(bus.resolve_sticker_url(77701, 1001), None);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn net_blocks_zalo_and_local_api_without_stalling_bus() {
    let dir = sandbox();
    fs::write(
        dir.join("net_guard.rhai"),
        r#"# @plugin name=net_guard version=1.0.0 permissions=net,messages
fn on_message(ev) {
    if ev.text == "zalo" {
        return http_get("https://tt-chat3-wpa.chat.zalo.me/api/test", "{}");
    }
    if ev.text == "local" {
        return http_get("http://127.0.0.1:19765/api/v1/status", "{}");
    }
    if ev.text == "slow" {
        let i = 0;
        while i < 50000 {
            i += 1;
        }
        return "done";
    }
    "ok"
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("net_denied.rhai"),
        r#"# @plugin name=net_denied version=1.0.0 permissions=messages
fn on_message(ev) {
    if ev.text == "denied" {
        return http_get("http://127.0.0.1:19999/webhook", "{}");
    }
    "ok"
}
"#,
    )
    .unwrap();

    let bus = std::sync::Arc::new(PluginBus::new(dir.clone(), String::new()));
    bus.set_local_api_port(Some(19765));
    bus.load_all();

    let t = thread();
    let mut msg = incoming_msg();

    msg.text = "zalo".into();
    bus.emit(&PluginEvent::message(&t, &msg));
    let snap = bus.snapshot();
    let guard_info = snap.iter().find(|p| p.name == "net_guard").unwrap();
    assert_eq!(guard_info.errors, 1);
    assert!(guard_info.last_error.contains("blocked Zalo service host"));

    msg.text = "local".into();
    bus.emit(&PluginEvent::message(&t, &msg));
    let snap = bus.snapshot();
    let guard_info = snap.iter().find(|p| p.name == "net_guard").unwrap();
    assert_eq!(guard_info.errors, 2);
    assert!(guard_info.last_error.contains("blocked local API port 19765"));

    msg.text = "denied".into();
    bus.emit(&PluginEvent::message(&t, &msg));
    let snap = bus.snapshot();
    let denied_info = snap.iter().find(|p| p.name == "net_denied").unwrap();
    assert_eq!(denied_info.errors, 1);
    assert!(denied_info.last_error.contains("net permission required"));

    msg.text = "slow".into();
    let slow_ev = PluginEvent::message(&t, &msg);
    let bus_bg = std::sync::Arc::clone(&bus);
    let handle = std::thread::spawn(move || {
        bus_bg.emit(&slow_ev);
    });
    let snap_while_running = bus.snapshot();
    assert!(snap_while_running.iter().any(|p| p.name == "net_guard"));
    handle.join().unwrap();

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ssrf_blocks_loopback_variants_and_localhost_subdomains_on_local_api_port() {
    for blocked in [
        "http://127.0.0.2:19765/api/v1/status",
        "http://[::ffff:127.0.0.1]:19765/api/v1/status",
        "http://foo.localhost:19765/api/v1/status",
        "http://0.0.0.0:19765/api/v1/status",
        "http://[::1]:19765/api/v1/status",
        "http://[::]:19765/api/v1/status",
    ] {
        let err = zalo_rust::plugins::validate_outbound_url(blocked, Some(19765))
            .expect_err(&format!("expected SSRF block for {blocked}"));
        assert!(
            err.contains("blocked local API port 19765"),
            "unexpected error for {blocked}: {err}"
        );
    }
    assert!(
        zalo_rust::plugins::validate_outbound_url("http://127.0.0.2:19999/ok", Some(19765))
            .is_ok()
    );
    assert!(
        zalo_rust::plugins::validate_outbound_url("https://example.com/sticker.png", Some(19765))
            .is_ok()
    );

    let dir = sandbox();
    fs::write(
        dir.join("net_variants.rhai"),
        r#"# @plugin name=net_variants version=1.0.0 permissions=net,messages
fn on_message(ev) {
    if ev.text == "v4_alt" {
        return http_get("http://127.0.0.2:19765/api/v1/status", "{}");
    }
    if ev.text == "v6_mapped" {
        return http_get("http://[::ffff:127.0.0.1]:19765/api/v1/status", "{}");
    }
    if ev.text == "sub_localhost" {
        return http_get("http://foo.localhost:19765/api/v1/status", "{}");
    }
    "ok"
}
"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.set_local_api_port(Some(19765));
    bus.load_all();

    let t = thread();
    let mut msg = incoming_msg();
    for (idx, kind) in ["v4_alt", "v6_mapped", "sub_localhost"].iter().enumerate() {
        msg.text = (*kind).into();
        bus.emit(&PluginEvent::message(&t, &msg));
        let snap = bus.snapshot();
        let info = snap.iter().find(|p| p.name == "net_variants").unwrap();
        assert_eq!(info.errors as usize, idx + 1, "failed on {kind}");
        assert!(
            info.last_error.contains("blocked local API port 19765"),
            "unexpected last_error for {kind}: {}",
            info.last_error
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn error_disabled_clears_commands_and_registries() {
    let dir = sandbox();
    fs::write(
        dir.join("flaky.rhai"),
        r#"# @plugin name=flaky version=1.0.0 permissions=messages,ui,stickers
fn on_load() {
    register_command("flakycmd");
    register_ui(#{
        badges: [#{ target: "thread", target_id: "t1", text: "FLAKY" }],
        quick_actions: [#{ id: "qa1", label: "QA1" }]
    });
    set_banner("b1", "Banner", "info");
    register_sticker_pack(#{
        id: "p1",
        name: "Flaky Pack",
        cate_id: 99123,
        thumbnail_template: "https://example.com/{cate_id}/{sticker_id}.png",
        items: [#{ id: "i1", sticker_id: 1, label: "One" }]
    });
}
fn on_message(ev) {
    let x = 1 / 0;
}
"#,
    )
    .unwrap();

    let bus = PluginBus::new(dir.clone(), String::new());
    bus.load_all();

    assert!(bus.has_command("flakycmd"));
    let ui_before = bus.ui_snapshot();
    assert_eq!(ui_before.badges.len(), 1);
    assert_eq!(ui_before.quick_actions.len(), 1);
    assert_eq!(ui_before.banners.len(), 1);
    assert_eq!(bus.sticker_packs().len(), 1);
    assert!(bus.resolve_sticker_url(99123, 1).is_some());

    for _ in 0..3 {
        bus.emit(&PluginEvent::message(&thread(), &incoming_msg()));
    }

    let snap = bus.snapshot();
    let flaky = snap.iter().find(|p| p.name == "flaky").unwrap();
    assert!(flaky.error_disabled);
    assert!(!flaky.enabled);
    assert!(!bus.has_command("flakycmd"));
    let ui_after = bus.ui_snapshot();
    assert!(ui_after.badges.is_empty());
    assert!(ui_after.quick_actions.is_empty());
    assert!(ui_after.banners.is_empty());
    assert!(bus.sticker_packs().is_empty());
    assert_eq!(bus.resolve_sticker_url(99123, 1), None);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sticker_cache_key_and_path_validation_rejects_traversal_and_session() {
    let key = zalo_rust::plugins::plugin_sticker_cache_key(
        "../evil",
        "../../pack",
        "../session.json",
    );
    assert!(key.starts_with("pstk_"));
    assert!(!key.contains(".."));
    assert!(!key.contains('/'));
    assert!(!key.contains('\\'));
    assert!(!key.contains('.'));

    let root = sandbox();
    let plugins_dir = root.join("plugins");
    let pack_dir = plugins_dir.join("pack");
    fs::create_dir_all(&pack_dir).unwrap();
    let ok_file = pack_dir.join("ok.png");
    fs::write(&ok_file, b"png").unwrap();
    let outside_session = root.join("session.json");
    fs::write(&outside_session, b"{}").unwrap();
    let inside_session = plugins_dir.join("session.json");
    fs::write(&inside_session, b"{}").unwrap();

    assert!(
        zalo_rust::plugins::resolve_plugin_sticker_local_path(&plugins_dir, "pack/ok.png").is_ok()
    );
    let outside_str = outside_session.to_string_lossy().into_owned();
    for bad in [
        "../session.json",
        "..\\session.json",
        "session.json",
        "file:///etc/passwd",
        "file://../session.json",
        "local:///etc/passwd",
        outside_str.as_str(),
    ] {
        assert!(
            zalo_rust::plugins::resolve_plugin_sticker_local_path(&plugins_dir, bad).is_err(),
            "expected path rejection for {bad}"
        );
    }

    assert!(!zalo_rust::plugins::is_valid_plugin_sticker_source_syntax(
        "../session.json",
        Some(19765)
    ));
    assert!(!zalo_rust::plugins::is_valid_plugin_sticker_source_syntax(
        "file:///tmp/a.png",
        Some(19765)
    ));
    assert!(!zalo_rust::plugins::is_valid_plugin_sticker_source_syntax(
        "http://127.0.0.1:19765/api/v1/status",
        Some(19765)
    ));
    assert!(zalo_rust::plugins::is_valid_plugin_sticker_source_syntax(
        "pack/ok.png",
        Some(19765)
    ));
    assert!(zalo_rust::plugins::is_valid_plugin_sticker_source_syntax(
        "https://example.com/a.png",
        Some(19765)
    ));

    let _ = fs::remove_dir_all(&root);
}

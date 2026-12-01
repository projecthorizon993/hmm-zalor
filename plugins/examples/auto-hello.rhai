# @plugin name=auto-hello version=0.1.0 description=Tu chao 1 lan/nguoi/ngay khi co tin moi
// Moi event duoc dua vao plugin qua bien `ev` (map) va `plugin_name` (string).
// Cac ham host: log, send_text, send_sticker, kv_get, kv_set, get_messages, now_day.
if ev["kind"] == "message" && !ev["outgoing"] {
    let key = `hello_${ev["sender"]}_${now_day()}`;
    if kv_get(key) == "" {
        send_text(ev["thread_id"], `Chao ${ev["sender"]} 👋`);
        kv_set(key, "1");
        log(`da chao ${ev["sender"]} trong ${ev["thread_name"]}`);
    }
}

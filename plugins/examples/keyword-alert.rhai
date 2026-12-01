# @plugin name=keyword-alert version=0.1.0 description=Log canh bao khi tin moi chua tu khoa
let keywords = ["deadline", "han chot", "gap"];
if ev["kind"] == "message" && !ev["outgoing"] {
    let t = ev["text"].to_lower();
    for kw in keywords {
        if t.contains(kw) {
            log(`⚠️ tu khoa "${kw}" trong tin cua ${ev["sender"]} (${ev["thread_name"]})`);
            break;
        }
    }
}

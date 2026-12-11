use std::collections::HashSet;

use zalo_rust::media_resources::ResourceLru;
use zalo_rust::mem_compact::{
    decompress_zstd, decompress_zstd_dict, CompactText, CompressedTextCache,
};
use zalo_rust::store::MessageStore;

fn synthetic_payload() -> String {
    let messages = (0..48)
        .map(|i| {
            format!(
                r#"{{"msg_id":"synthetic-{i}","thread_id":"thread-synthetic","sender_name":"Synthetic Sender","text":"Xin chào, đây là nội dung tin nhắn tổng hợp để kiểm tra nén dữ liệu hội thoại Zalo.","msg_type":"chat.text","ts":1700000000,"is_outgoing":false,"raw_json":{{"mentions":[],"reactions":[],"status":"sent"}}}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("{{\"messages\":[{messages}]}}")
}

#[test]
fn compact_text_compresses_synthetic_zalo_json_and_round_trips() {
    let payload = synthetic_payload();
    let compact = CompactText::from_str(&payload);
    assert!(compact.is_compressed());
    assert!(compact.heap_bytes() * 2 < payload.len());
    assert_eq!(compact.decompress().as_deref(), Some(payload.as_str()));

    let short = CompactText::from_str("short synthetic text");
    assert!(!short.is_compressed());
    assert_eq!(short.decompress().as_deref(), Some("short synthetic text"));
}

#[test]
fn zstd_decompression_respects_output_limits() {
    let payload = synthetic_payload();
    let plain = payload.as_bytes();
    let standard = zalo_rust::mem_compact::compress_zstd(plain, 3).expect("synthetic data compresses");
    let dictionary = zalo_rust::mem_compact::compress_zstd_dict(plain).expect("synthetic data compresses");
    assert!(decompress_zstd(&standard, plain.len() - 1).is_none());
    assert!(decompress_zstd_dict(&dictionary, plain.len() - 1).is_none());
    assert_eq!(decompress_zstd(&standard, plain.len()).as_deref(), Some(plain));
    assert_eq!(decompress_zstd_dict(&dictionary, plain.len()).as_deref(), Some(plain));
}

#[test]
fn compressed_text_cache_enforces_entry_and_byte_budgets() {
    let text = synthetic_payload();
    let mut cache = CompressedTextCache::new(2, usize::MAX);
    cache.insert("oldest".into(), &text);
    cache.insert("middle".into(), &text);
    cache.insert("newest".into(), &text);
    assert_eq!(cache.len(), 2);
    assert!(!cache.contains_key("oldest"));
    assert_eq!(cache.get_text("middle").as_deref(), Some(text.as_str()));

    let per_entry = CompactText::from_str(&text).heap_bytes();
    let byte_budget = per_entry + "second".len();
    let mut byte_bounded = CompressedTextCache::new(10, byte_budget);
    byte_bounded.insert("first".into(), &text);
    byte_bounded.insert("second".into(), &text);
    assert_eq!(byte_bounded.len(), 1);
    assert!(!byte_bounded.contains_key("first"));
    assert!(byte_bounded.contains_key("second"));
    assert!(byte_bounded.used_bytes() <= byte_budget);
}

#[test]
fn inactive_thread_trim_preserves_active_and_keeps_newest_inactive_messages() {
    let mut threads = vec![
        zalo_rust::chat::Thread {
            id: "active".into(),
            messages: (0..5).map(|i| zalo_rust::chat::ChatMessage { id: i.to_string(), ..Default::default() }).collect(),
            ..Default::default()
        },
        zalo_rust::chat::Thread {
            id: "inactive".into(),
            messages: (0..6).map(|i| zalo_rust::chat::ChatMessage { id: i.to_string(), ..Default::default() }).collect(),
            ..Default::default()
        },
    ];
    let trimmed = zalo_rust::mem_compact::trim_inactive_threads(&mut threads, Some("active"), 2);
    assert_eq!(trimmed, vec!["inactive"]);
    assert_eq!(threads[0].messages.len(), 5);
    assert_eq!(threads[1].messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["4", "5"]);
}

#[test]
fn message_store_bounds_cache_and_compact_maintenance_succeeds_in_memory() {
    let store = MessageStore::open(":memory:").expect("in-memory store opens");
    let cache_size: i64 = store.conn.query_row("PRAGMA cache_size", [], |row| row.get(0)).expect("cache size is readable");
    assert_eq!(cache_size, -2000);
    store.maintenance_compact().expect("maintenance succeeds for in-memory SQLite");
}

#[test]
fn resource_lru_shrinks_without_evicting_protected_entries() {
    let mut lru = ResourceLru::new(100);
    lru.insert("oldest".into(), 40);
    lru.insert("protected".into(), 40);
    lru.insert("newest".into(), 20);
    let protected = HashSet::from(["protected".to_owned()]);
    let evicted = lru.shrink_to_budget(50, &protected);
    assert_eq!(evicted, vec!["oldest", "newest"]);
    assert_eq!(lru.used(), 40);
}

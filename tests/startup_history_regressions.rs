use zalo_rust::chat::{ChatMessage, Thread};
use zalo_rust::store::{MessageStore, StoredMessage, StoredThread};

fn fixture_thread(id: &str, message_id: &str) -> Thread {
    let mut thread = Thread {
        id: id.into(),
        name: "User A".into(),
        preview: "Snapshot preview".into(),
        time: "12:00".into(),
        avatar: Some("https://example.invalid/avatar.png".into()),
        messages: vec![ChatMessage {
            id: message_id.into(),
            text: "Snapshot message".into(),
            sender: "User A".into(),
            ts: 1_780_000_000_000,
            ..Default::default()
        }],
        ..Default::default()
    };
    thread.unread.last_seen_id = Some(message_id.into());
    thread
}

#[test]
fn startup_snapshot_keeps_sidebar_and_imports_snapshot_only_messages() {
    let mut db = MessageStore::open(":memory:").unwrap();
    let first = fixture_thread("1000000000000000001", "fixture-1");
    let second = fixture_thread("1000000000000000002", "fixture-2");
    let input = serde_json::to_vec(&[&first, &second]).unwrap();

    let startup = db.ingest_startup_snapshot(input.as_slice()).unwrap();
    assert_eq!(
        startup.iter().map(|t| &t.id).collect::<Vec<_>>(),
        vec![&first.id, &second.id]
    );
    assert!(startup.iter().all(|t| t.messages.is_empty()));
    assert_eq!(startup[0].name, first.name);
    assert_eq!(startup[0].preview, first.preview);
    assert_eq!(startup[0].avatar, first.avatar);
    assert_eq!(startup[0].unread.last_seen_id, first.unread.last_seen_id);
    let stored = db.messages_for(&first.id, 20).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].text, "Snapshot message");
}

#[test]
fn startup_snapshot_leaves_current_sqlite_messages_intact_across_failed_import_and_retry() {
    let mut db = MessageStore::open(":memory:").unwrap();
    let thread = fixture_thread("1000000000000000001", "fixture-1");
    db.upsert_message(&StoredMessage {
        msg_id: "fixture-1".into(),
        thread_id: thread.id.clone(),
        sender_id: "fixture-sender".into(),
        sender_name: "User A".into(),
        text: "More recent SQLite content".into(),
        msg_type: "text".into(),
        ts: 1_780_000_000_001,
        is_outgoing: false,
        raw_json: "{}".into(),
    })
    .unwrap();
    let first = serde_json::to_string(&thread).unwrap();

    assert!(db
        .ingest_startup_snapshot(format!("[{first},{{").as_bytes())
        .is_err());
    let restored = db
        .ingest_startup_snapshot(format!("[{first}]").as_bytes())
        .unwrap();
    assert_eq!(restored.len(), 1);
    let stored = db.messages_for(&thread.id, 20).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].text, "More recent SQLite content");
}

#[test]
fn sqlite_startup_summaries_include_metadata_without_hydrating_messages() {
    let mut db = MessageStore::open(":memory:").unwrap();
    let thread_id = "1000000000000000001";
    db.upsert_thread(&StoredThread {
        thread_id: thread_id.into(),
        name: "User A".into(),
        last_ts: 1_780_000_000_000,
        last_read_msg_id: "fixture-1".into(),
        ..Default::default()
    })
    .unwrap();
    db.upsert_message(&StoredMessage {
        msg_id: "fixture-1".into(),
        thread_id: thread_id.into(),
        sender_id: "fixture-sender".into(),
        sender_name: "User A".into(),
        text: "SQLite preview".into(),
        msg_type: "text".into(),
        ts: 1_780_000_000_000,
        is_outgoing: false,
        raw_json: "{}".into(),
    })
    .unwrap();

    let mut summaries = Vec::new();
    db.hydrate_thread_summaries(&mut summaries).unwrap();
    assert_eq!(summaries.len(), 1);
    assert!(summaries[0].messages.is_empty());
    assert_eq!(summaries[0].preview, "SQLite preview");
    assert_eq!(
        summaries[0].unread.last_seen_id.as_deref(),
        Some("fixture-1")
    );
}

#[test]
fn local_history_page_reads_only_the_selected_conversation() {
    let mut db = MessageStore::open(":memory:").unwrap();
    let input: Vec<_> = (1..=3)
        .map(|i| fixture_thread(&format!("100000000000000000{i}"), &format!("fixture-{i}")))
        .collect();
    db.ingest_startup_snapshot(serde_json::to_vec(&input).unwrap().as_slice())
        .unwrap();
    let mut selected = Thread {
        id: input[1].id.clone(),
        ..Default::default()
    };
    db.hydrate_thread_page(&mut selected, 20).unwrap();
    assert_eq!(selected.messages.len(), 1);
    assert_eq!(selected.messages[0].id, "fixture-2");
}

#[test]
fn late_local_history_cannot_replace_a_more_recent_selection() {
    use zalo_rust::gui::LocalHistoryRequest;
    let current = LocalHistoryRequest::new("account-2", "fixture-thread", 8, 3);
    let previous_account = LocalHistoryRequest::new("account-1", "fixture-thread", 7, 3);
    let previous_selection = LocalHistoryRequest::new("account-2", "fixture-thread", 8, 1);
    assert!(!previous_account.is_current(Some(&current), "account-2", "fixture-thread", 8));
    assert!(!previous_selection.is_current(Some(&current), "account-2", "fixture-thread", 8));
    assert!(!current.is_current(Some(&current), "account-2", "other-thread", 8));
    assert!(current.is_current(Some(&current), "account-2", "fixture-thread", 8));
}

#[test]
fn startup_selects_the_most_recent_visible_conversation_without_message_bodies() {
    use std::collections::HashSet;
    use zalo_rust::gui::startup_selected_thread_index;

    let mut hidden = fixture_thread("1000000000000000001", "fixture-1");
    let mut recent = fixture_thread("1000000000000000002", "fixture-2");
    let mut older = fixture_thread("1000000000000000003", "fixture-3");
    hidden.presentation.last_message_ts = 1_780_000_002_000;
    recent.presentation.last_message_ts = 1_780_000_001_000;
    older.presentation.last_message_ts = 1_780_000_000_000;
    let hidden_ids = HashSet::from([hidden.id.clone()]);
    let mut summaries = vec![older, hidden, recent];
    summaries
        .iter_mut()
        .for_each(|thread| thread.messages.clear());

    assert_eq!(
        startup_selected_thread_index(&summaries, &hidden_ids),
        Some(2)
    );
}

#[test]
fn local_page_restores_snapshot_wire_metadata_without_overwriting_sqlite_text() {
    let mut db = MessageStore::open(":memory:").unwrap();
    let mut thread = fixture_thread("1000000000000000001", "fixture-1");
    thread.messages[0].wire_ref.fields.insert(
        "mentions".into(),
        serde_json::json!([{"uid":"1000000000000000002", "pos":0, "len":6}]),
    );
    let mut stored = StoredMessage::from(&thread.messages[0]);
    stored.thread_id = thread.id.clone();
    stored.text = "Current SQLite text".into();
    db.upsert_message(&stored).unwrap();
    db.ingest_startup_snapshot(serde_json::to_vec(&[&thread]).unwrap().as_slice())
        .unwrap();

    let mut page = Thread {
        id: thread.id.clone(),
        ..Default::default()
    };
    db.hydrate_thread_page(&mut page, 20).unwrap();
    assert_eq!(page.messages[0].text, "Current SQLite text");
    assert_eq!(
        page.messages[0].wire_ref.fields.get("mentions"),
        thread.messages[0].wire_ref.fields.get("mentions")
    );
}

#[test]
fn startup_remaps_legacy_cloud_history_to_the_restored_session_id() {
    let mut db = MessageStore::open(":memory:").unwrap();
    let mut thread = fixture_thread("1000000000000000001", "fixture-1");
    thread.name = "Cloud của tôi".into();
    let mut summaries = db
        .ingest_startup_snapshot(serde_json::to_vec(&[&thread]).unwrap().as_slice())
        .unwrap();
    let canonical = "1000000000000000002";

    db.hydrate_gui_thread_summaries(&mut summaries, canonical)
        .unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].id, canonical);
    assert!(db.messages_for(&thread.id, 20).unwrap().is_empty());
    assert_eq!(
        db.messages_for(canonical, 20).unwrap()[0].msg_id,
        "fixture-1"
    );
}

#[test]
fn snapshot_duplicate_prefers_cloud_even_when_the_regular_thread_appears_first() {
    let mut db = MessageStore::open(":memory:").unwrap();
    let other = fixture_thread("1000000000000000001", "same-fixture");
    let mut cloud = fixture_thread("1000000000000000002", "same-fixture");
    cloud.name = "Cloud của tôi".into();
    let input = serde_json::to_vec(&[&other, &cloud]).unwrap();

    db.ingest_startup_snapshot(input.as_slice()).unwrap();
    assert!(db.messages_for(&other.id, 20).unwrap().is_empty());
    assert_eq!(db.messages_for(&cloud.id, 20).unwrap().len(), 1);
}

#[test]
fn expiry_clears_preserved_startup_snapshot_content() {
    let mut db = MessageStore::open(":memory:").unwrap();
    let thread = fixture_thread("1000000000000000001", "fixture-1");
    db.ingest_startup_snapshot(serde_json::to_vec(&[&thread]).unwrap().as_slice())
        .unwrap();

    let mut tombstone = StoredMessage::from(&thread.messages[0]);
    tombstone.thread_id = thread.id.clone();
    tombstone.text = zalo_rust::chat::VANISH_EXPIRED_TEXT.into();
    tombstone.raw_json.clear();
    db.upsert_message(&tombstone).unwrap();
    let snapshot: String = db
        .conn
        .query_row(
            "SELECT startup_snapshot_json FROM messages WHERE msg_id = ?1",
            ["fixture-1"],
            |row| row.get(0),
        )
        .unwrap();
    assert!(snapshot.is_empty());
    let mut page = Thread {
        id: thread.id,
        ..Default::default()
    };
    db.hydrate_thread_page(&mut page, 20).unwrap();
    assert_eq!(page.messages[0].text, zalo_rust::chat::VANISH_EXPIRED_TEXT);
}

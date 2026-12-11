use rusqlite::Connection;
use zalo_rust::chat::{apply_vanish_expiry, ChatMessage, Thread};
use zalo_rust::store::{persist_threads, MessageStore, StoredMessage, StoredThread};

fn message(id: &str, thread_id: &str) -> StoredMessage {
    StoredMessage {
        msg_id: id.into(),
        thread_id: thread_id.into(),
        sender_id: "sender".into(),
        sender_name: String::new(),
        text: "Restored".into(),
        msg_type: "chat.text".into(),
        ts: 1_793_425_680_000,
        is_outgoing: false,
        raw_json: String::new(),
    }
}

#[test]
fn delete_for_me_limits_id_deletion_to_one_conversation_and_message() {
    let mut store = MessageStore::open(":memory:").unwrap();
    let first = message("first", "thread-a");
    let second = message("second", "thread-a");
    let other = message("other", "thread-b");
    for msg in [&first, &second, &other] {
        store.upsert_message(msg).unwrap();
    }
    store.delete_message("thread-a", "other", first.ts).unwrap();
    assert_eq!(store.count_messages("thread-a").unwrap(), 2);
    assert_eq!(store.count_messages("thread-b").unwrap(), 1);
    store.delete_message("thread-a", "first", first.ts).unwrap();
    assert_eq!(store.messages_for("thread-a", 10).unwrap(), [second]);
}

#[test]
fn delete_for_me_resolves_a_restored_storage_alias_within_its_conversation() {
    use sha2::{Digest, Sha256};

    let mut store = MessageStore::open(":memory:").unwrap();
    let digest =
        Sha256::digest([8_u64.to_be_bytes().as_slice(), b"thread-a", b"server-id"].concat());
    let alias = message(&format!("backup:{digest:x}"), "thread-a");
    let live = message("server-id", "thread-b");
    store.upsert_message(&alias).unwrap();
    store.upsert_message(&live).unwrap();
    store
        .delete_message("thread-a", "server-id", alias.ts)
        .unwrap();
    assert_eq!(store.count_messages("thread-a").unwrap(), 0);
    assert_eq!(store.messages_for("thread-b", 10).unwrap(), [live]);
}

#[test]
fn hydration_restores_wire_identity_only_when_the_local_id_matches() {
    for (cached_id, should_restore) in [("restored", true), ("", false)] {
        let mut store = MessageStore::open(":memory:").unwrap();
        store
            .upsert_thread(&StoredThread {
                thread_id: "thread-a".into(),
                ..Default::default()
            })
            .unwrap();
        let mut restored = message("restored", "thread-a");
        restored.raw_json = r#"{"backup_wire":{"msgId":"restored","cliMsgId":"client-id"}}"#.into();
        store.upsert_message(&restored).unwrap();
        store.conn.execute(
            "INSERT INTO backup_media (msg_id, data, extension) VALUES ('restored', X'01', 'pdf')",
            [],
        ).unwrap();
        let mut threads = vec![Thread {
            id: "thread-a".into(),
            messages: vec![ChatMessage {
                id: cached_id.into(),
                text: restored.text,
                ts: restored.ts,
                ..Default::default()
            }],
            ..Default::default()
        }];
        store.hydrate_threads(&mut threads, 10).unwrap();
        assert_eq!(threads[0].messages.len(), 1);
        assert_eq!(
            threads[0].messages[0].wire_ref.client_id.is_some(),
            should_restore
        );
        assert_eq!(
            threads[0].messages[0].backup_media_ref.is_some(),
            should_restore
        );
    }
}

#[test]
fn single_thread_hydration_keeps_distinct_restored_ids_with_matching_content() {
    let mut store = MessageStore::open(":memory:").unwrap();
    for id in ["first", "second"] {
        let mut restored = message(id, "thread-a");
        restored.raw_json = serde_json::json!({"backup_wire": {"msgId": id}}).to_string();
        store.upsert_message(&restored).unwrap();
    }

    let mut thread = Thread {
        id: "thread-a".into(),
        ..Default::default()
    };
    assert_eq!(store.hydrate_single_thread(&mut thread, 10).unwrap(), 2);
    let mut ids: Vec<_> = thread
        .messages
        .iter()
        .map(|message| message.action_message_id().unwrap())
        .collect();
    ids.sort();
    assert_eq!(ids, ["first", "second"]);
}

#[test]
fn expiring_restored_media_removes_only_the_tombstoned_attachment() {
    let mut store = MessageStore::open(":memory:").unwrap();
    for id in ["expiring", "active"] {
        store.upsert_message(&message(id, "thread-a")).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO backup_media (msg_id, data, extension) VALUES (?1, X'01', 'jpg')",
                [id],
            )
            .unwrap();
    }
    let mut expired = ChatMessage {
        id: "expiring".into(),
        backup_media_ref: Some("backup-media:expiring".into()),
        ..Default::default()
    };
    let cached = Thread {
        id: "thread-a".into(),
        messages: vec![expired.clone()],
        ..Default::default()
    };
    apply_vanish_expiry(&mut expired);
    assert!(expired.backup_media_ref.is_none());
    persist_threads(
        &mut store,
        &[Thread {
            messages: vec![expired],
            ..cached.clone()
        }],
    )
    .unwrap();
    let retained = store
        .conn
        .prepare("SELECT msg_id FROM backup_media")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(retained, ["active"]);
    let mut threads = vec![cached];
    store.hydrate_threads(&mut threads, 10).unwrap();
    let expiring = threads[0]
        .messages
        .iter()
        .find(|msg| msg.id == "expiring")
        .unwrap();
    assert!(expiring.backup_media_ref.is_none());
    let active = threads[0]
        .messages
        .iter()
        .find(|msg| msg.id == "active")
        .unwrap();
    assert!(active.backup_media_ref.is_some());
}

#[test]
fn opening_a_newer_database_leaves_its_journal_mode_unchanged() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("future.db");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("PRAGMA journal_mode = DELETE; PRAGMA user_version = 999;")
        .unwrap();
    drop(connection);
    assert!(MessageStore::open(path.to_str().unwrap()).is_err());
    let connection = Connection::open(path).unwrap();
    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode, "delete");
}

#[test]
fn migrating_v5_keeps_active_attachments_and_removes_recalled_ones() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("v5.db");
    let name = path.to_str().unwrap();
    let mut store = MessageStore::open(name).unwrap();
    store
        .upsert_message(&message("restored", "thread-a"))
        .unwrap();
    let mut recalled = message("recalled", "thread-a");
    recalled.is_outgoing = true;
    recalled.msg_type = "chat.undo".into();
    recalled.text = "Legacy recall text".into();
    store.upsert_message(&recalled).unwrap();
    store
        .conn
        .execute_batch(
            "INSERT INTO backup_media (msg_id, data, extension)
                 VALUES ('restored', X'01', 'jpg'), ('recalled', X'02', 'jpg');
         DROP TRIGGER clear_inactive_backup_media;
         ALTER TABLE backup_media DROP COLUMN preview_data;
         PRAGMA user_version = 5;",
        )
        .unwrap();
    drop(store);
    let store = MessageStore::open(name).unwrap();
    let (original, preview): (Vec<u8>, Option<Vec<u8>>) = store
        .conn
        .query_row(
            "SELECT data, preview_data FROM backup_media WHERE msg_id = 'restored'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(original, [1]);
    assert!(preview.is_none());
    let recalled: bool = store
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM backup_media WHERE msg_id = 'recalled')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!recalled);
}

#[test]
fn persisting_restored_file_keeps_its_kind_even_with_a_generic_snapshot() {
    use zalo_rust::message_model::MessageKind;

    let mut store = MessageStore::open(":memory:").unwrap();
    let mut thread = Thread {
        id: "thread-a".into(),
        messages: vec![ChatMessage {
            id: "restored".into(),
            text: "Restored file".into(),
            ts: 1_793_425_680_000,
            backup_local_id: Some("restored".into()),
            kind: MessageKind::File,
            wire_ref: zalo_rust::message_model::WireMessageRef::from_raw(
                &serde_json::json!({"msgId": "restored"}),
            ),
            ..Default::default()
        }],
        ..Default::default()
    };
    persist_threads(&mut store, std::slice::from_ref(&thread)).unwrap();
    assert_eq!(
        store.messages_for("thread-a", 1).unwrap()[0].msg_type,
        "chat.file"
    );
    thread.messages[0].kind = MessageKind::Text;
    persist_threads(&mut store, &[thread]).unwrap();
    assert_eq!(
        store.messages_for("thread-a", 1).unwrap()[0].msg_type,
        "chat.file"
    );
}

use zalo_rust::chat::{ChatMessage, Thread, VanishSetting};
use zalo_rust::history_sync::{
    compute_local_db_window, decide_history_load_outcome, is_server_msg_id,
    next_cloud_page_action, next_escalated_db_window, oldest_server_msg_id,
    should_auto_hydrate_thread, CloudPageAction, HistoryLoadOutcome,
};
use zalo_rust::store::{persist_received_messages, MessageStore, StoredMessage, StoredThread};

fn sample_stored_msg(thread_id: &str, msg_id: &str, text: &str, ts: i64) -> StoredMessage {
    StoredMessage {
        msg_id: msg_id.into(),
        thread_id: thread_id.into(),
        sender_id: "u1".into(),
        sender_name: "Alice".into(),
        text: text.into(),
        msg_type: "chat.text".into(),
        ts,
        is_outgoing: false,
        raw_json: String::new(),
    }
}

#[test]
fn oldest_server_msg_id_skips_local_synthetic_ids() {
    let msgs = vec![
        ChatMessage {
            id: "out_1700000001".into(),
            ..Default::default()
        },
        ChatMessage {
            id: "msg_1700000002".into(),
            ..Default::default()
        },
        ChatMessage {
            id: "0".into(),
            ..Default::default()
        },
        ChatMessage {
            id: "500100".into(),
            ..Default::default()
        },
        ChatMessage {
            id: "500200".into(),
            ..Default::default()
        },
    ];
    assert!(!is_server_msg_id(""));
    assert!(!is_server_msg_id("0"));
    assert!(!is_server_msg_id("out_1700000001"));
    assert!(is_server_msg_id("500100"));
    assert_eq!(oldest_server_msg_id(&msgs).as_deref(), Some("500100"));
}

#[test]
fn count_messages_tracks_total_rows_beyond_page_limit() {
    let mut store = MessageStore::open(":memory:").unwrap();
    for i in 1..=5 {
        store
            .upsert_message(&sample_stored_msg(
                "t_count",
                &format!("{}", 1000 + i),
                &format!("msg {i}"),
                i * 1000,
            ))
            .unwrap();
    }
    assert_eq!(store.count_messages("t_count").unwrap(), 5); // (INV-4)
    assert_eq!(store.count_messages("t_missing").unwrap(), 0);
    let page = store.messages_for("t_count", 2).unwrap();
    assert_eq!(page.len(), 2);
    assert!(store.count_messages("t_count").unwrap() > page.len());
}

#[test]
fn oldest_msg_id_skips_zero_and_synthetic_ids() {
    let mut store = MessageStore::open(":memory:").unwrap();
    store
        .upsert_message(&sample_stored_msg("t_zero", "0", "zero id", 1000))
        .unwrap();
    store
        .upsert_message(&sample_stored_msg(
            "t_zero",
            "out_1700000001",
            "local echo",
            2000,
        ))
        .unwrap();
    assert_eq!(store.oldest_msg_id("t_zero"), None);

    store
        .upsert_message(&sample_stored_msg("t_zero", "500100", "real older", 3000))
        .unwrap();
    store
        .upsert_message(&sample_stored_msg("t_zero", "500200", "real newer", 4000))
        .unwrap();
    assert_eq!(store.oldest_msg_id("t_zero").as_deref(), Some("500100"));
}

#[test]
fn hydrate_single_thread_returns_raw_rows_before_ram_dedup() {
    let mut store = MessageStore::open(":memory:").unwrap();
    // Target thread has 3 raw SQLite rows where two share identical text within 5 seconds,
    // so RAM dedup collapses them into 2 messages while raw_rows remains 3.
    store
        .upsert_message(&sample_stored_msg("t_target", "1001", "hello", 10_000))
        .unwrap();
    store
        .upsert_message(&sample_stored_msg("t_target", "1002", "hello", 12_000))
        .unwrap();
    store
        .upsert_message(&sample_stored_msg("t_target", "1003", "world", 20_000))
        .unwrap();
    // Unrelated thread rows must not leak into the target thread.
    store
        .upsert_message(&sample_stored_msg("t_other", "2001", "other msg", 15_000))
        .unwrap();

    let mut target = Thread {
        id: "t_target".into(),
        ..Default::default()
    };
    let raw_rows = store.hydrate_single_thread(&mut target, 50).unwrap();
    assert_eq!(raw_rows, 3); // (INV-4)
    assert_eq!(target.messages.len(), 2);
    assert!(target.messages.iter().all(|m| m.text != "other msg"));
}

#[test]
fn next_cloud_page_action_continues_when_page_has_no_new_messages_but_cursor_advances() {
    assert_eq!(
        next_cloud_page_action("500100", false, 20, 20, true, false, Some("499900".into())),
        CloudPageAction::Continue {
            next_cursor: "499900".into(),
            next_is_old: false,
        }
    );

    // Cold-storage transition (`isOld = 0` -> `1`) retries the same cursor via getoldv2.
    assert_eq!(
        next_cloud_page_action("500100", false, 20, 20, true, true, Some("500100".into())),
        CloudPageAction::SwitchToOldStorage
    );

    // Server explicitly says no more pages.
    assert_eq!(
        next_cloud_page_action("500100", true, 20, 25, false, true, Some("499900".into())),
        CloudPageAction::Exhausted
    );

    // Non-advancing or invalid ("0") cursor with more_after=true is Stalled (retryable),
    // NOT Exhausted, so it never permanently locks out load-more.
    assert_eq!(
        next_cloud_page_action("500100", true, 20, 20, true, true, Some("500100".into())),
        CloudPageAction::Stalled
    );
    assert_eq!(
        next_cloud_page_action("500100", true, 20, 20, true, true, Some("0".into())),
        CloudPageAction::Stalled
    );
    assert_eq!(
        next_cloud_page_action("500100", true, 20, 20, true, true, None),
        CloudPageAction::Stalled
    );
}

#[test]
fn decide_history_load_outcome_never_locks_out_on_transient_error() {
    assert_eq!(
        decide_history_load_outcome(true, true, 20, 20, 20, 500, true, true),
        HistoryLoadOutcome::TransientError
    );
    assert_eq!(
        decide_history_load_outcome(true, true, 20, 20, 20, 500, false, true),
        HistoryLoadOutcome::TransientError
    );
}

#[test]
fn decide_history_load_outcome_uses_raw_rows_for_local_exhaustion_and_silences_dm_auto_hydrate() {
    // RAM dedup shrank 20 raw rows to 18 messages, but raw_db_rows (20) < load_limit (500)
    // still detects local exhaustion cleanly so ReachedStart fires when server is exhausted.
    assert_eq!(
        decide_history_load_outcome(true, true, 18, 18, 20, 500, true, false),
        HistoryLoadOutcome::ReachedStart
    );

    // If SQLite hit the query cap (`raw_db_rows == load_limit`), local DB may still have older rows.
    assert_eq!(
        decide_history_load_outcome(true, true, 20, 20, 500, 500, true, false),
        HistoryLoadOutcome::Silent
    );

    // 1-1 DM auto-hydrate with no new messages must not spam the status bar.
    assert_eq!(
        decide_history_load_outcome(false, false, 10, 10, 10, 500, false, false),
        HistoryLoadOutcome::Silent
    );

    // Explicit user click on 1-1 DM shows the local-exhausted hint.
    assert_eq!(
        decide_history_load_outcome(false, true, 10, 10, 10, 500, false, false),
        HistoryLoadOutcome::DirectChatLocalExhausted
    );

    // Delivering additional messages always reports LoadedMore.
    assert_eq!(
        decide_history_load_outcome(false, false, 10, 35, 35, 500, false, false),
        HistoryLoadOutcome::LoadedMore { added: 25 }
    );
}

#[test]
fn should_auto_hydrate_thread_hydrates_dm_once_then_stops_on_subsequent_clicks() {
    let preload = MessageStore::PRELOAD_MSGS;
    // First time opening a 1-1 DM with <= 20 messages triggers one-shot hydration.
    assert!(should_auto_hydrate_thread(true, 12, preload, false, false));
    // Once recorded in `hydrated_threads`, clicking back and forth does not re-trigger,
    // even though 1-1 DMs do not set `history_reached_start`.
    assert!(!should_auto_hydrate_thread(true, 12, preload, true, false));
    // Even for an empty thread, `already_hydrated = true` prevents infinite loops.
    assert!(!should_auto_hydrate_thread(true, 0, preload, true, false));
    // Threads already past PRELOAD_MSGS do not auto-hydrate on switch.
    assert!(!should_auto_hydrate_thread(
        true,
        preload + 1,
        preload,
        false,
        false
    ));
    // Threads marked reached_start do not auto-hydrate.
    assert!(!should_auto_hydrate_thread(true, 12, preload, false, true));
}

#[test]
fn local_db_window_escalates_past_duplicate_window_and_resets_on_progress() {
    let first = compute_local_db_window(20, 0);
    assert_eq!(first, 500);
    // Full raw window (500 rows) collapsed to 20 deduped messages -> escalate next click to 800.
    let escalated = next_escalated_db_window(first, 500, 20, 20);
    assert_eq!(escalated, Some(800));
    assert_eq!(compute_local_db_window(20, escalated.unwrap()), 800);

    // Once new messages are delivered or DB is exhausted (< load_limit), escalation resets.
    assert_eq!(next_escalated_db_window(800, 800, 45, 20), None);
    assert_eq!(next_escalated_db_window(800, 620, 20, 20), None);
}

#[test]
fn history_persist_preserves_stored_vanish_and_read_point() {
    let mut store = MessageStore::open(":memory:").unwrap();
    store
        .upsert_thread_with_vanish_intent(
            &StoredThread {
                thread_id: "t_vanish".into(),
                name: "Group A".into(),
                is_group: true,
                last_ts: 10_000,
                vanish_duration_sec: 3600,
                vanish_started_at_sec: 1_700_000_000,
                last_read_msg_id: "999999".into(),
            },
            true,
        )
        .unwrap();

    // Simulate a stale history snapshot with older vanish settings and older read point.
    let mut stale_snapshot = Thread {
        id: "t_vanish".into(),
        name: "Group A".into(),
        is_group: true,
        vanish: Some(VanishSetting {
            duration_sec: 60,
            started_at_sec: 1_600_000_000,
        }),
        ..Default::default()
    };
    stale_snapshot.unread.last_seen_id = Some("111111".into());
    stale_snapshot.messages.push(ChatMessage {
        id: "500001".into(),
        sender: "Alice".into(),
        text: "older history msg".into(),
        ts: 5_000,
        ..Default::default()
    });

    persist_received_messages(&mut store, &[stale_snapshot]).unwrap();

    let mut reloaded = Thread {
        id: "t_vanish".into(),
        ..Default::default()
    };
    store.hydrate_single_thread(&mut reloaded, 50).unwrap();
    assert_eq!(reloaded.vanish.as_ref().map(|v| v.duration_sec), Some(3600));
    assert_eq!(
        reloaded.vanish.as_ref().map(|v| v.started_at_sec),
        Some(1_700_000_000)
    );
    assert_eq!(reloaded.unread.last_seen_id.as_deref(), Some("999999"));
    assert_eq!(reloaded.messages.len(), 1);
}

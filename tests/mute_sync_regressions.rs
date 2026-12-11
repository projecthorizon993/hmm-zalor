//! Regression tests for 2-way mute snapshot and control event sync.

use serde_json::json;
use zalo_rust::call::decode_polled_control_events;
use zalo_rust::chat::{extract_mute_controls, has_mute_control_items, Thread};
use zalo_rust::unread::{extract_mute_map, merge_mute_metadata_at};

fn make_thread(id: &str, is_group: bool) -> Thread {
    Thread {
        id: id.to_string(),
        name: format!("Thread {id}"),
        is_group,
        ..Default::default()
    }
}

#[test]
fn extract_mute_map_keeps_entry_when_mute_mode_is_not_one() {
    let payload = json!({
        "error_code": 0,
        "data": {
            "chatEntries": [
                { "id": "1001", "duration": -1, "muteMode": 2 },
                { "id": "1002", "duration": -1, "muteMode": 3 },
                { "id": "1003", "duration": -1, "muteMode": 0 },
                { "id": "1004", "duration": -1 }
            ],
            "groupChatEntries": [
                { "id": "2001", "duration": -1, "muteMode": 2 }
            ]
        }
    });

    let map = extract_mute_map(&payload, 1_700_000_000).expect("mute map");
    assert_eq!(map.get("1001"), Some(&-1));
    assert_eq!(map.get("1002"), Some(&-1));
    assert_eq!(map.get("1003"), Some(&-1));
    assert_eq!(map.get("1004"), Some(&-1));
    assert_eq!(map.get("g2001"), Some(&-1));
}

#[test]
fn extract_mute_map_uses_server_remaining_time_when_start_time_is_zero() {
    let payload = json!({
        "error_code": 0,
        "data": {
            "chatEntries": [
                {
                    "id": "1005",
                    "duration": 3600,
                    "startTime": 0,
                    "systemTime": 1_700_000_000,
                    "currentTime": 1_700_000_600,
                    "muteMode": 2
                }
            ],
            "groupChatEntries": []
        }
    });

    let skewed_now = 1_700_050_000;
    let map = extract_mute_map(&payload, skewed_now).expect("mute map");
    assert_eq!(map.get("1005"), Some(&(skewed_now + 3000)));
}

#[test]
fn extract_mute_map_drops_entry_when_timed_mute_expired_on_server() {
    let payload = json!({
        "error_code": 0,
        "data": {
            "chatEntries": [
                {
                    "id": "1006",
                    "duration": 3600,
                    "startTime": 1_700_000_000,
                    "systemTime": 1_700_000_000,
                    "currentTime": 1_700_004_000,
                    "muteMode": 1
                }
            ],
            "groupChatEntries": []
        }
    });

    let map = extract_mute_map(&payload, 1_700_004_000).expect("mute map");
    assert!(!map.contains_key("1006"));
}

#[test]
fn merge_mute_metadata_marks_group_and_dm_muted_when_mute_mode_is_two() {
    let payload = json!({
        "error_code": 0,
        "data": {
            "chatEntries": [
                { "id": "3001", "duration": -1, "muteMode": 2 }
            ],
            "groupChatEntries": [
                { "id": "4001", "duration": -1, "muteMode": 2 }
            ]
        }
    });

    let mut threads = vec![
        make_thread("3001", false),
        make_thread("g4001", true),
        make_thread("5001", false),
    ];
    merge_mute_metadata_at(&mut threads, &payload, 1_700_000_000);

    assert!(threads[0].unread.muted);
    assert!(threads[0].presentation.muted);
    assert!(threads[1].unread.muted);
    assert!(threads[1].presentation.muted);
    assert!(!threads[2].unread.muted);
    assert!(!threads[2].presentation.muted);
}

#[test]
fn extract_mute_controls_keeps_muted_when_set_event_has_mute_mode_two() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "mute",
                    "act": "set",
                    "data": {
                        "toId": "6001",
                        "muteType": 2,
                        "muteMode": 2,
                        "duration": -1,
                        "systemTime": 1_700_000_000
                    }
                }
            }
        ]
    });

    let events = extract_mute_controls(&payload, 1_700_000_100);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].thread_id, "g6001");
    assert!(events[0].is_group);
    assert!(events[0].muted);
    assert_eq!(events[0].settings_until, Some(-1));
}

#[test]
fn extract_mute_controls_ignores_expired_set_event_when_timed_mute_in_past() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "mute",
                    "act": "set",
                    "data": {
                        "toId": "6002",
                        "muteType": 1,
                        "muteMode": 1,
                        "duration": 3600,
                        "systemTime": 1_700_000_000
                    }
                }
            }
        ]
    });

    let events = extract_mute_controls(&payload, 1_700_010_000);
    assert!(events.is_empty());
}

#[test]
fn extract_mute_controls_emits_unmute_when_act_is_unset() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "mute",
                    "act": "unset",
                    "data": {
                        "toId": "6003",
                        "muteType": 1,
                        "duration": -1
                    }
                }
            }
        ]
    });

    let events = extract_mute_controls(&payload, 1_700_000_100);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].thread_id, "6003");
    assert!(!events[0].muted);
    assert_eq!(events[0].settings_until, None);
}

#[test]
fn decode_polled_control_events_requests_mute_resync_when_initial_cursor_has_mute() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "mute",
                    "act": "unset",
                    "data": {
                        "toId": "7001",
                        "muteType": 1,
                        "duration": -1
                    }
                }
            }
        ]
    });

    let decoded = decode_polled_control_events(&payload, true, 1_700_000_100);
    assert!(decoded.mute.is_empty());
    assert!(decoded.mute_needs_resync);
}

#[test]
fn decode_polled_control_events_preserves_mute_events_when_cursor_is_live() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "mute",
                    "act": "set",
                    "data": {
                        "toId": "7002",
                        "muteType": 2,
                        "muteMode": 2,
                        "duration": -1
                    }
                }
            }
        ]
    });

    let decoded = decode_polled_control_events(&payload, false, 1_700_000_100);
    assert_eq!(decoded.mute.len(), 1);
    assert_eq!(decoded.mute[0].thread_id, "g7002");
    assert!(decoded.mute[0].muted);
    assert!(!decoded.mute_needs_resync);
}

#[test]
fn decode_polled_control_events_requests_mute_resync_when_initial_cursor_has_only_expired_set() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "mute",
                    "act": "set",
                    "data": {
                        "toId": "7003",
                        "muteType": 1,
                        "muteMode": 1,
                        "duration": 3600,
                        "systemTime": 1_700_000_000
                    }
                }
            }
        ]
    });

    let decoded = decode_polled_control_events(&payload, true, 1_700_010_000);
    assert!(decoded.mute.is_empty());
    assert!(decoded.mute_needs_resync);
}

#[test]
fn has_mute_control_items_returns_false_when_no_mute_controls_present() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "typing",
                    "act": "typing",
                    "data": {}
                }
            }
        ]
    });

    assert!(!has_mute_control_items(&payload));
}

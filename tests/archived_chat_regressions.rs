//! Regression tests for split Priority / Other ("Uu tien" / "Khac") inbox protocol,
//! WebSocket/control parsing, endpoint host validation, optimistic reconciliation,
//! FIFO mutation ordering, resync retries, account isolation, and sidebar tab filtering.
//!
//! Uses only synthetic identifiers and offline payloads (no network, no real user data).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::cookie::CookieStore;
use serde_json::json;
use zalo_rust::call::decode_polled_control_events;
use zalo_rust::chat::{
    build_archived_chat_list_params, build_archived_chat_status_update_params,
    build_archived_chat_update_params, canonical_archived_thread_id, count_other_inbox_unread,
    evaluate_archived_resync_snapshot, extract_archived_chat_controls,
    extract_archived_chat_status_controls, is_archived_status_epoch_current,
    is_thread_archived_in_set, matches_account_activation, parse_archived_chat_list,
    parse_archived_chat_status_setting, parse_archived_chat_status_update,
    parse_archived_chat_update, process_fifo_channel, raw_archived_item_id,
    resolve_split_priority_inbox_for_uin, should_apply_archived_list_snapshot,
    should_emit_archived_list_sync, thread_matches_inbox_filter, ArchivedChatItem,
    ArchivedChatListSnapshot, ArchivedMembershipState, ArchivedResyncEval, ArchivedResyncState,
    InboxTabFilter, SplitPriorityOptimisticState, SplitPriorityUpdateEffect, Thread,
};
use zalo_rust::endpoints;
use zalo_rust::session::{is_valid_label_host, Domains, Session};

fn sample_thread(id: &str, is_group: bool, hidden: bool) -> Thread {
    let mut t = Thread {
        id: id.to_string(),
        name: format!("Thread {id}"),
        is_group,
        ..Default::default()
    };
    t.presentation.hidden = hidden;
    t
}

fn item(id: &str, item_type: u8) -> ArchivedChatItem {
    ArchivedChatItem {
        id: id.to_string(),
        item_type,
    }
}

// ---------------------------------------------------------------------------
// Endpoint wiring and `label` host validation (#13)
// ---------------------------------------------------------------------------

#[test]
fn includes_verified_label_and_wpa_chat_hosts_when_domains_are_initialized() {
    let domains = Domains::default();
    let verified_label = endpoints::service("label").expect("label service must exist");
    assert_eq!(domains.label, verified_label);
    assert_eq!(
        domains.candidates("label").first().map(String::as_str),
        Some(verified_label)
    );
    assert_eq!(
        domains.candidates("wpa_chat").first().map(String::as_str),
        Some(endpoints::WPA_CHAT)
    );
}

#[test]
fn falls_back_to_verified_wpa_chat_when_wpa_chat_slot_is_empty() {
    let mut domains = Domains::default();
    domains.wpa_chat.clear();
    assert_eq!(
        domains.candidates("wpa_chat"),
        vec![endpoints::WPA_CHAT.to_string()]
    );
}

#[test]
fn includes_valid_zalo_label_fallback_when_service_map_provides_https_zalo_host() {
    let mut domains = Domains::default();
    let verified_label = endpoints::service("label").expect("label service must exist");
    domains.apply_service_map(&json!({
        "label": [
            "https://label-alt.chat.zalo.me/",
            "https://label-wpa.api.zaloapp.com/"
        ]
    }));
    let cands = domains.candidates("label");
    assert_eq!(cands[0], verified_label);
    assert!(cands.iter().any(|h| h == "https://label-alt.chat.zalo.me"));
    assert!(cands
        .iter()
        .any(|h| h == "https://label-wpa.api.zaloapp.com"));
}

#[test]
fn excludes_non_zalo_and_http_label_hosts_when_applied_via_service_map() {
    let mut domains = Domains::default();
    domains.apply_service_map(&json!({
        "label": [
            "http://label-wpa.chat.zalo.me/",
            "https://label-alt.example.invalid/",
            "https://chat.zalo.me.attacker.invalid/",
            "https://user:pass@label-wpa.chat.zalo.me/",
            "https://label-wpa.chat.zalo.me:8443/"
        ]
    }));
    let cands = domains.candidates("label");
    assert!(!cands.iter().any(|h| h.starts_with("http://")));
    assert!(!cands.iter().any(|h| h.contains("example.invalid")));
    assert!(!cands.iter().any(|h| h.contains("attacker.invalid")));
    assert!(!cands.iter().any(|h| h.contains("user:pass")));
    assert!(!cands.iter().any(|h| h.contains(":8443")));
}

#[test]
fn excludes_non_zalo_and_http_label_hosts_when_healing_from_verified() {
    let mut domains = Domains {
        label: "https://label-alt.example.invalid".to_string(),
        ..Default::default()
    };
    domains.heal_from_verified();
    let cands = domains.candidates("label");
    assert!(!cands.iter().any(|h| h.contains("example.invalid")));

    let mut http_domains = Domains {
        label: "http://label-wpa.chat.zalo.me".to_string(),
        ..Default::default()
    };
    http_domains.heal_from_verified();
    let http_cands = http_domains.candidates("label");
    assert!(!http_cands.iter().any(|h| h.starts_with("http://")));
}

#[test]
fn excludes_non_zalo_and_http_label_hosts_when_remembered_or_assigned_directly() {
    let domains = Domains {
        label: "https://label-alt.example.invalid".to_string(),
        ..Default::default()
    };
    domains.remember_winner("label", "http://label-wpa.chat.zalo.me");
    domains.remember_winner("label", "https://evil.example.invalid");
    let cands = domains.candidates("label");
    assert_eq!(
        cands,
        vec![endpoints::service("label")
            .expect("label service must exist")
            .to_string()]
    );
    assert!(!is_valid_label_host("http://label-wpa.chat.zalo.me"));
    assert!(!is_valid_label_host("https://label-alt.example.invalid"));
    assert!(is_valid_label_host("https://label-wpa.chat.zalo.me"));
    assert!(is_valid_label_host("https://label-wpa.api.zaloapp.com"));
}

#[test]
fn excludes_malformed_empty_dns_label_hosts_when_validating_label_origin() {
    assert!(!is_valid_label_host("https://..chat.zalo.me"));
    assert!(!is_valid_label_host("https://a..chat.zalo.me"));
    assert!(!is_valid_label_host("https://label-wpa.chat.zalo.me."));
    assert!(!is_valid_label_host("https://.zaloapp.com"));
}

#[test]
fn replaces_poisoned_label_slot_when_service_map_supplies_valid_https_zalo_host() {
    let mut domains = Domains {
        label: "https://evil.example.invalid".to_string(),
        ..Default::default()
    };
    domains.apply_service_map(&json!({
        "label": ["https://label-alt.chat.zalo.me/"]
    }));
    assert_eq!(domains.label, "https://label-alt.chat.zalo.me");
}

#[test]
fn omits_zpw_sek_cookie_when_label_domain_uses_http_or_non_zalo_host() {
    let mut session = Session::new(false, false, false).expect("session init");
    session.domains.label = "https://label-alt.example.invalid".to_string();
    session.seed_zpw_sek_cookies("synthetic-sek-token");

    let evil_url = reqwest::Url::parse("https://label-alt.example.invalid").unwrap();
    assert!(session.jar.cookies(&evil_url).is_none());

    let http_label_url = reqwest::Url::parse("http://label-wpa.chat.zalo.me").unwrap();
    session.domains.label = http_label_url.as_str().trim_end_matches('/').to_string();
    session.seed_zpw_sek_cookies("synthetic-sek-token");
    assert!(session.jar.cookies(&http_label_url).is_none());
}

#[test]
fn seeds_zpw_sek_cookie_when_label_domain_is_valid_https_zalo_host() {
    let mut session = Session::new(false, false, false).expect("session init");
    session.domains.label = "https://label-alt.chat.zalo.me".to_string();
    session.seed_zpw_sek_cookies("synthetic-sek-token");

    let valid_url = reqwest::Url::parse("https://label-alt.chat.zalo.me").unwrap();
    let cookie_header = session
        .jar
        .cookies(&valid_url)
        .expect("valid https Zalo label host must receive zpw_sek cookie");
    assert!(cookie_header
        .to_str()
        .unwrap()
        .contains("zpw_sek=synthetic-sek-token"));
}

// ---------------------------------------------------------------------------
// Canonical and raw ID normalization
// ---------------------------------------------------------------------------

#[test]
fn strips_group_prefixes_when_normalizing_raw_archived_item_ids() {
    assert_eq!(raw_archived_item_id("10001"), "10001");
    assert_eq!(raw_archived_item_id("g90001"), "90001");
    assert_eq!(raw_archived_item_id("G90001"), "90001");
    assert_eq!(raw_archived_item_id("group_90001"), "90001");
    assert_eq!(raw_archived_item_id("g_90001"), "90001");
}

#[test]
fn returns_empty_string_when_raw_archived_item_id_is_zero_or_blank() {
    assert_eq!(raw_archived_item_id("0"), "");
    assert_eq!(raw_archived_item_id("   "), "");
}

#[test]
fn disambiguates_group_from_direct_ids_when_checking_archived_membership() {
    assert_eq!(canonical_archived_thread_id("10001", false), "10001");
    assert_eq!(canonical_archived_thread_id("90001", true), "g90001");
    assert_eq!(canonical_archived_thread_id("g90001", true), "g90001");
    assert_eq!(canonical_archived_thread_id("group_90001", true), "g90001");

    let mut archived = HashSet::new();
    archived.insert(canonical_archived_thread_id("12345", true));
    assert!(is_thread_archived_in_set("g12345", true, &archived));
    assert!(is_thread_archived_in_set("12345", true, &archived));
    assert!(!is_thread_archived_in_set("12345", false, &archived));
}

// ---------------------------------------------------------------------------
// Wire request parameter builders
// ---------------------------------------------------------------------------

#[test]
fn builds_list_params_when_version_and_imei_are_provided() {
    assert_eq!(
        build_archived_chat_list_params(7, "test-imei-0001"),
        json!({
            "version": 7,
            "imei": "test-imei-0001",
        })
    );
}

#[test]
fn builds_archive_group_params_when_archiving_group_thread() {
    let archive_group =
        build_archived_chat_update_params("g90001", true, true, 7, "test-imei-0001").unwrap();
    assert_eq!(
        archive_group,
        json!({
            "ids": [{ "id": "90001", "type": 1 }],
            "version": 7,
            "actionType": 0,
            "imei": "test-imei-0001",
        })
    );
}

#[test]
fn builds_unarchive_direct_params_when_moving_direct_thread_to_priority() {
    let unarchive_direct =
        build_archived_chat_update_params("10001", false, false, 8, "test-imei-0001").unwrap();
    assert_eq!(
        unarchive_direct,
        json!({
            "ids": [{ "id": "10001", "type": 0 }],
            "version": 8,
            "actionType": 1,
            "imei": "test-imei-0001",
        })
    );
}

#[test]
fn rejects_update_params_when_thread_id_is_empty_or_zero() {
    assert!(build_archived_chat_update_params("", false, true, 0, "imei").is_err());
    assert!(build_archived_chat_update_params("0", true, true, 0, "imei").is_err());
}

#[test]
fn builds_status_update_params_when_toggling_split_inbox() {
    assert_eq!(
        build_archived_chat_status_update_params(true),
        json!({ "archivedChatStatus": 1 })
    );
    assert_eq!(
        build_archived_chat_status_update_params(false),
        json!({ "archivedChatStatus": 0 })
    );
}

// ---------------------------------------------------------------------------
// Response parsers: single-behavior tests (#14) and non-object rejection (#2)
// ---------------------------------------------------------------------------

#[test]
fn parses_and_deduplicates_items_when_archived_list_response_is_valid() {
    let payload = json!({
        "error_code": 0,
        "data": {
            "version": "15",
            "items": [
                { "id": "10001", "type": 0 },
                { "id": 90001, "type": 1 },
                { "id": "90001", "type": 1 },
                { "id": "0", "type": 0 }
            ]
        }
    });
    let snap = parse_archived_chat_list(&payload).unwrap();
    assert_eq!(snap.version, 15);
    assert_eq!(snap.items, Some(vec![item("10001", 0), item("90001", 1)]));
}

#[test]
fn returns_empty_item_list_when_archived_list_contains_empty_array() {
    let empty_list = parse_archived_chat_list(&json!({
        "error_code": 0,
        "data": { "version": 16, "items": [] }
    }))
    .unwrap();
    assert_eq!(empty_list.items, Some(vec![]));
    assert_eq!(empty_list.version, 16);
}

#[test]
fn returns_none_items_when_archived_list_omits_items_field() {
    let unchanged = parse_archived_chat_list(&json!({
        "error_code": 0,
        "data": { "version": 16 }
    }))
    .unwrap();
    assert_eq!(unchanged.items, None);
    assert_eq!(unchanged.version, 16);
}

#[test]
fn rejects_archived_list_when_top_level_error_code_is_nonzero() {
    assert!(parse_archived_chat_list(&json!({
        "error_code": 114,
        "error_message": "Invalid parameter"
    }))
    .is_err());
}

#[test]
fn rejects_archived_list_when_nested_data_error_code_is_nonzero() {
    assert!(parse_archived_chat_list(&json!({
        "error_code": 0,
        "data": { "error_code": -102, "error_message": "Expired" }
    }))
    .is_err());
}

#[test]
fn parses_archived_list_when_data_is_stringified_json() {
    let list_snap = parse_archived_chat_list(&json!({
        "error_code": 0,
        "data": "{\"version\":19,\"items\":[{\"id\":\"20001\",\"type\":0},{\"id\":\"80001\",\"type\":1}]}"
    }))
    .unwrap();
    assert_eq!(list_snap.version, 19);
    assert_eq!(
        list_snap.items,
        Some(vec![item("20001", 0), item("80001", 1)])
    );
}

#[test]
fn rejects_archived_list_when_stringified_data_contains_an_error() {
    assert!(parse_archived_chat_list(&json!({
        "error_code": 0,
        "data": "{\"error_code\":-102,\"error_message\":\"Expired\"}"
    }))
    .is_err());
}

#[test]
fn rejects_archived_list_when_response_is_not_a_json_object() {
    assert!(parse_archived_chat_list(&json!("<html>502 Bad Gateway</html>")).is_err());
    assert!(parse_archived_chat_list(&json!(null)).is_err());
    assert!(parse_archived_chat_list(&json!([])).is_err());
}

#[test]
fn sets_need_sync_when_update_response_contains_need_sync_or_need_resync() {
    let r_sync = parse_archived_chat_update(&json!({
        "error_code": 0,
        "data": { "version": 20, "needSync": true }
    }))
    .unwrap();
    assert_eq!(r_sync.version, 20);
    assert!(r_sync.need_sync);

    let r_resync = parse_archived_chat_update(&json!({
        "error_code": 0,
        "data": { "version": "21", "needResync": true }
    }))
    .unwrap();
    assert_eq!(r_resync.version, 21);
    assert!(r_resync.need_sync);

    let r_resync_int = parse_archived_chat_update(&json!({
        "error_code": 0,
        "data": { "version": 22, "needResync": 1 }
    }))
    .unwrap();
    assert!(r_resync_int.need_sync);
}

#[test]
fn clears_need_sync_when_update_response_flags_are_false() {
    let r_clean = parse_archived_chat_update(&json!({
        "error_code": 0,
        "data": { "version": 23, "needSync": false, "needResync": false }
    }))
    .unwrap();
    assert_eq!(r_clean.version, 23);
    assert!(!r_clean.need_sync);
}

#[test]
fn rejects_archived_update_when_error_code_is_nonzero() {
    assert!(parse_archived_chat_update(&json!({
        "error_code": 429,
        "error_message": "Too many requests"
    }))
    .is_err());
}

#[test]
fn parses_archived_update_when_data_is_stringified_json() {
    let upd = parse_archived_chat_update(&json!({
        "error_code": 0,
        "data": "{\"version\":20,\"needResync\":true}"
    }))
    .unwrap();
    assert_eq!(upd.version, 20);
    assert!(upd.need_sync);
}

#[test]
fn rejects_archived_update_when_stringified_data_contains_an_error() {
    assert!(parse_archived_chat_update(&json!({
        "error_code": 0,
        "data": "{\"error_code\":114,\"error_message\":\"Bad version\"}"
    }))
    .is_err());
}

#[test]
fn rejects_archived_update_when_response_is_not_a_json_object() {
    assert!(parse_archived_chat_update(&json!("OK")).is_err());
    assert!(parse_archived_chat_update(&json!(null)).is_err());
    assert!(parse_archived_chat_update(&json!(123)).is_err());
}

#[test]
fn parses_status_setting_when_payload_is_flat_or_nested() {
    assert_eq!(
        parse_archived_chat_status_setting(&json!({
            "error_code": 0,
            "data": { "archived_chat_status": 1, "show_online_status": 1 }
        }))
        .unwrap(),
        Some(true)
    );
    assert_eq!(
        parse_archived_chat_status_setting(&json!({
            "error_code": 0,
            "data": { "archived_chat_status": 0 }
        }))
        .unwrap(),
        Some(false)
    );
    assert_eq!(
        parse_archived_chat_status_setting(&json!({
            "error_code": 0,
            "data": { "setting": { "archived_chat_status": "1" } }
        }))
        .unwrap(),
        Some(true)
    );
}

#[test]
fn returns_none_when_status_setting_field_is_absent() {
    assert_eq!(
        parse_archived_chat_status_setting(&json!({
            "error_code": 0,
            "data": { "show_online_status": 1 }
        }))
        .unwrap(),
        None
    );
}

#[test]
fn rejects_status_setting_when_error_code_is_nonzero() {
    assert!(parse_archived_chat_status_setting(&json!({
        "error_code": 600,
        "error_message": "Session expired"
    }))
    .is_err());
}

#[test]
fn parses_status_setting_when_data_is_stringified_json() {
    let setting = parse_archived_chat_status_setting(&json!({
        "error_code": 0,
        "data": "{\"setting\":{\"archived_chat_status\":1}}"
    }))
    .unwrap();
    assert_eq!(setting, Some(true));
}

#[test]
fn rejects_status_response_when_stringified_data_contains_an_error() {
    assert!(parse_archived_chat_status_setting(&json!({
        "error_code": 0,
        "data": "{\"error_code\":600,\"error_message\":\"Unauthorized\"}"
    }))
    .is_err());
}

#[test]
fn rejects_status_setting_when_response_is_not_a_json_object() {
    assert!(parse_archived_chat_status_setting(&json!("plain text")).is_err());
    assert!(parse_archived_chat_status_setting(&json!(false)).is_err());
}

#[test]
fn accepts_status_update_when_envelope_reports_error_code_zero() {
    assert!(parse_archived_chat_status_update(&json!({
        "error_code": 0,
        "error_message": "Successful.",
        "data": ""
    }))
    .is_ok());
}

#[test]
fn rejects_status_update_when_envelope_reports_nonzero_error_code() {
    assert!(parse_archived_chat_status_update(&json!({
        "error_code": 600,
        "error_message": "Session expired"
    }))
    .is_err());
}

#[test]
fn rejects_status_update_when_response_is_not_a_json_object() {
    assert!(parse_archived_chat_status_update(&json!("<html>error</html>")).is_err());
    assert!(parse_archived_chat_status_update(&json!(null)).is_err());
    assert!(parse_archived_chat_status_update(&json!([0])).is_err());
}

// ---------------------------------------------------------------------------
// WebSocket and lp_control extractors + initial-cursor reconciliation (#1)
// ---------------------------------------------------------------------------

#[test]
fn extracts_archived_chat_controls_when_ws_payload_has_object_and_stringified_data() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "archived_chat",
                    "act": "update",
                    "data": {
                        "version": 31,
                        "items": [
                            { "id": "10001", "type": 0 },
                            { "id": "90002", "type": 1 }
                        ]
                    }
                }
            },
            {
                "content": {
                    "act_type": "archived_chat",
                    "act": "update",
                    "data": "{\"version\":32,\"items\":[{\"id\":\"10002\",\"type\":0}]}"
                }
            },
            {
                "content": {
                    "act_type": "archived_chat",
                    "act": "noop",
                    "data": { "version": 99 }
                }
            }
        ]
    });

    let archived_evs = extract_archived_chat_controls(&payload);
    assert_eq!(archived_evs.len(), 2);
    assert_eq!(archived_evs[0].version, 31);
    assert_eq!(archived_evs[0].items.len(), 2);
    assert_eq!(archived_evs[0].items[1].to_canonical_thread_id(), "g90002");
    assert_eq!(archived_evs[1].version, 32);
    assert_eq!(archived_evs[1].items[0].to_canonical_thread_id(), "10002");
}

#[test]
fn extracts_status_controls_when_ws_payload_has_object_and_stringified_data() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "my_settings",
                    "act": "update",
                    "data": { "archived_chat_status": 1 }
                }
            },
            {
                "content": {
                    "act_type": "my_settings",
                    "act": "update",
                    "data": "{\"archived_chat_status\":0}"
                }
            }
        ]
    });

    let status_evs = extract_archived_chat_status_controls(&payload);
    assert_eq!(status_evs.len(), 2);
    assert!(status_evs[0].enabled);
    assert!(!status_evs[1].enabled);
}

#[test]
fn ignores_malformed_archived_control_data_when_content_is_stringified_or_invalid() {
    let payload = json!({
        "controls": [
            {
                "content": "{\"act_type\":\"archived_chat\",\"act\":\"update\",\"data\":{\"version\":41,\"items\":[{\"id\":\"70001\",\"type\":1}]}}"
            },
            {
                "content": {
                    "act_type": "archived_chat",
                    "act": "update",
                    "data": "not-json"
                }
            }
        ]
    });

    let archived_evs = extract_archived_chat_controls(&payload);
    assert_eq!(archived_evs.len(), 1);
    assert_eq!(archived_evs[0].version, 41);
    assert_eq!(archived_evs[0].items[0].to_canonical_thread_id(), "g70001");
}

#[test]
fn ignores_malformed_status_control_data_when_content_is_stringified_or_invalid() {
    let payload = json!({
        "controls": [
            {
                "content": "{\"act_type\":\"my_settings\",\"act\":\"update\",\"data\":{\"setting\":{\"archived_chat_status\":1}}}"
            },
            {
                "content": {
                    "act_type": "my_settings",
                    "act": "update",
                    "data": "not-json"
                }
            }
        ]
    });

    let status_evs = extract_archived_chat_status_controls(&payload);
    assert_eq!(status_evs.len(), 1);
    assert!(status_evs[0].enabled);
}

#[test]
fn preserves_archived_chat_controls_when_initial_cursor_poll_arrives() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "archived_chat",
                    "act": "update",
                    "data": { "version": 45, "items": [{ "id": "10001", "type": 0 }] }
                }
            }
        ]
    });
    let batch = decode_polled_control_events(&payload, true, 1_700_000_000);
    assert_eq!(batch.archived_chat.len(), 1);
    assert_eq!(batch.archived_chat[0].version, 45);
    assert!(!batch.archived_status_needs_resync);
}

#[test]
fn flags_status_resync_without_applying_replay_when_initial_cursor_poll_contains_status_update() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "my_settings",
                    "act": "update",
                    "data": { "archived_chat_status": 0 }
                }
            }
        ]
    });
    let batch = decode_polled_control_events(&payload, true, 1_700_000_000);
    assert!(batch.archived_chat_status.is_empty());
    assert!(batch.archived_status_needs_resync);
}

#[test]
fn emits_direct_status_events_when_subsequent_cursor_poll_contains_status_update() {
    let payload = json!({
        "controls": [
            {
                "content": {
                    "act_type": "my_settings",
                    "act": "update",
                    "data": { "archived_chat_status": 1 }
                }
            }
        ]
    });
    let batch = decode_polled_control_events(&payload, false, 1_700_000_000);
    assert_eq!(batch.archived_chat_status.len(), 1);
    assert!(batch.archived_chat_status[0].enabled);
    assert!(!batch.archived_status_needs_resync);
}

// ---------------------------------------------------------------------------
// Per-account split setting resolution at startup / same-account login (#3)
// ---------------------------------------------------------------------------

#[test]
fn restores_per_account_split_setting_when_account_has_saved_entry() {
    let mut by_uin = HashMap::new();
    by_uin.insert("acct_a".to_string(), false);
    by_uin.insert("acct_b".to_string(), true);

    assert!(!resolve_split_priority_inbox_for_uin(Some("acct_a"), &by_uin));
    assert!(resolve_split_priority_inbox_for_uin(Some("acct_b"), &by_uin));
}

#[test]
fn defaults_split_setting_to_false_when_account_has_no_saved_entry() {
    let mut by_uin = HashMap::new();
    by_uin.insert("acct_b".to_string(), true);

    assert!(!resolve_split_priority_inbox_for_uin(Some("acct_c"), &by_uin));
}

#[test]
fn defaults_split_setting_to_false_when_uin_is_missing_or_empty() {
    let mut by_uin = HashMap::new();
    by_uin.insert("acct_a".to_string(), true);

    assert!(!resolve_split_priority_inbox_for_uin(None, &by_uin));
    assert!(!resolve_split_priority_inbox_for_uin(Some(""), &by_uin));
}

// ---------------------------------------------------------------------------
// Account isolation across switches and A -> B -> A roundtrips (#4, #10)
// ---------------------------------------------------------------------------

#[test]
fn accepts_account_event_when_uin_and_activation_generation_match() {
    assert!(matches_account_activation("acct_a", 7, "acct_a", 7));
}

#[test]
fn rejects_account_event_when_active_account_switches_to_another_uin() {
    assert!(!matches_account_activation("acct_a", 7, "acct_b", 8));
    assert!(!matches_account_activation("", 7, "acct_b", 7));
    assert!(!matches_account_activation("acct_a", 7, "", 7));
}

#[test]
fn rejects_stale_same_uin_event_when_activation_generation_advances_after_roundtrip_switch() {
    assert!(!matches_account_activation("acct_a", 7, "acct_a", 9));
}

#[test]
fn removes_group_and_clears_pending_baseline_when_group_left_for_active_account() {
    let mut state = ArchivedMembershipState::default();
    state.set_local("g90001", true, true);
    let (_prev, op_seq) = state.begin_toggle("g90001", true, false);
    assert!(state.on_group_left("g90001"));
    assert!(!state.is_archived("g90001", true));
    assert!(!state.apply_thread_updated("g90001", true, false, true, op_seq, 0, None, false));
    assert!(!state.is_archived("g90001", true));
}

// ---------------------------------------------------------------------------
// Confirmed baseline rollback for split setting (#6)
// ---------------------------------------------------------------------------

#[test]
fn rolls_back_split_setting_to_confirmed_enabled_when_earlier_enable_succeeds_and_later_disable_fails()
{
    let mut state = SplitPriorityOptimisticState::default();
    let (prev1, seq1) = state.begin_toggle(false);
    let (prev2, seq2) = state.begin_toggle(true);
    assert!(!prev1);
    assert!(!prev2);

    assert_eq!(
        state.on_update_result(seq1, true, prev1, true),
        SplitPriorityUpdateEffect::NoUiChange
    );
    assert_eq!(
        state.on_update_result(seq2, false, prev2, false),
        SplitPriorityUpdateEffect::Apply(true)
    );
    assert!(!state.has_in_flight());
}

#[test]
fn keeps_pending_split_choice_when_earlier_toggle_succeeds_before_newer_toggle_finishes() {
    let mut state = SplitPriorityOptimisticState::default();
    let (prev1, seq1) = state.begin_toggle(false);
    let (prev2, seq2) = state.begin_toggle(true);

    assert_eq!(
        state.on_update_result(seq1, true, prev1, true),
        SplitPriorityUpdateEffect::NoUiChange
    );
    assert!(state.has_in_flight());
    assert_eq!(
        state.on_update_result(seq2, false, prev2, true),
        SplitPriorityUpdateEffect::Apply(false)
    );
    assert!(!state.has_in_flight());
}

#[test]
fn rolls_back_split_setting_to_synced_value_when_server_sync_arrives_during_failing_toggle() {
    let mut state = SplitPriorityOptimisticState::default();
    let (prev1, seq1) = state.begin_toggle(false);

    assert_eq!(state.on_synced(true), SplitPriorityUpdateEffect::NoUiChange);
    assert_eq!(
        state.on_update_result(seq1, false, prev1, false),
        SplitPriorityUpdateEffect::Apply(true)
    );
}

#[test]
fn ignores_late_superseded_split_completion_when_newer_toggle_already_confirmed() {
    let mut state = SplitPriorityOptimisticState::default();
    let (prev1, seq1) = state.begin_toggle(false);
    let (prev2, seq2) = state.begin_toggle(true);

    assert_eq!(
        state.on_update_result(seq2, false, prev2, true),
        SplitPriorityUpdateEffect::Apply(false)
    );
    assert_eq!(
        state.on_update_result(seq1, true, prev1, true),
        SplitPriorityUpdateEffect::NoUiChange
    );
    assert!(!state.has_in_flight());
}

// ---------------------------------------------------------------------------
// Confirmed baseline rollback for archived thread membership (#7)
// ---------------------------------------------------------------------------

#[test]
fn rolls_back_thread_to_other_when_earlier_archive_succeeds_and_later_unarchive_fails() {
    let mut state = ArchivedMembershipState::default();
    let (prev1, seq1) = state.begin_toggle("g90001", true, true);
    let (prev2, seq2) = state.begin_toggle("g90001", true, false);
    assert!(!prev1);
    assert!(!prev2);
    assert!(!state.is_archived("g90001", true));

    assert!(!state.apply_thread_updated("g90001", true, true, prev1, seq1, 10, None, true));
    assert!(!state.is_archived("g90001", true));

    assert!(state.apply_thread_updated("g90001", true, false, prev2, seq2, 10, None, false));
    assert!(state.is_archived("g90001", true));
}

#[test]
fn rolls_back_thread_to_snapshot_membership_when_fresh_snapshot_arrives_during_failing_move() {
    let mut state = ArchivedMembershipState::default();
    let (_prev1, _seq1) = state.begin_toggle("g90001", true, true);
    let (prev2, seq2) = state.begin_toggle("g90001", true, false);

    assert!(state.apply_snapshot_preserving_in_flight(vec![item("90001", 1)], 12));
    assert!(!state.is_archived("g90001", true));

    assert!(state.apply_thread_updated("g90001", true, false, prev2, seq2, 12, None, false));
    assert!(state.is_archived("g90001", true));
}

#[test]
fn preserves_pending_move_in_ui_when_fresh_snapshot_arrives_before_move_completes() {
    let mut state = ArchivedMembershipState::default();
    let (_prev, _seq) = state.begin_toggle("10001", false, true);
    assert!(state.is_archived("10001", false));

    assert!(state.apply_snapshot_preserving_in_flight(vec![item("90002", 1)], 5));
    assert!(state.is_archived("10001", false));
    assert!(state.is_archived("g90002", true));
    assert_eq!(state.version, 5);
}

// ---------------------------------------------------------------------------
// Status epoch race guard (#8) and FIFO mutation ordering (#9)
// ---------------------------------------------------------------------------

#[test]
fn rejects_overlapping_status_read_when_write_completion_bumps_epoch() {
    let write_admit_epoch = 10u64;
    let read_start_epoch = write_admit_epoch;
    let write_complete_epoch = write_admit_epoch + 1;
    assert!(!is_archived_status_epoch_current(
        read_start_epoch,
        write_complete_epoch
    ));
}

#[test]
fn accepts_status_read_when_started_after_write_completion() {
    let write_complete_epoch = 11u64;
    let read_start_epoch = write_complete_epoch;
    assert!(is_archived_status_epoch_current(
        read_start_epoch,
        write_complete_epoch
    ));
}

#[test]
fn executes_queued_mutations_in_fifo_order_when_earlier_operation_takes_longer() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<(u64, u64)>();
        let executed = Arc::new(Mutex::new(Vec::<u64>::new()));
        let executed_clone = executed.clone();
        let consumer = tokio::spawn(process_fifo_channel(rx, move |(seq, delay_ms)| {
            let log = executed_clone.clone();
            async move {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                log.lock().unwrap().push(seq);
            }
        }));

        tx.send((1, 40)).unwrap();
        tx.send((2, 0)).unwrap();
        tx.send((3, 15)).unwrap();
        tx.send((4, 0)).unwrap();
        drop(tx);

        consumer.await.unwrap();
        assert_eq!(*executed.lock().unwrap(), vec![1, 2, 3, 4]);
    });
}

// ---------------------------------------------------------------------------
// Stale snapshot rejection and resync retry state (#11, #12)
// ---------------------------------------------------------------------------

#[test]
fn rejects_resync_snapshot_when_snapshot_version_is_older_than_ack_version() {
    let eval = evaluate_archived_resync_snapshot(
        12,
        ArchivedChatListSnapshot {
            version: 11,
            items: Some(vec![item("10001", 0)]),
        },
    );
    assert_eq!(eval, ArchivedResyncEval::StillPending);
}

#[test]
fn applies_resync_snapshot_when_snapshot_version_matches_ack_version_with_items() {
    let expected = vec![item("10001", 0), item("90001", 1)];
    let eval = evaluate_archived_resync_snapshot(
        12,
        ArchivedChatListSnapshot {
            version: 12,
            items: Some(expected.clone()),
        },
    );
    assert_eq!(
        eval,
        ArchivedResyncEval::Apply {
            items: expected,
            snapshot_version: 12,
        }
    );
}

#[test]
fn keeps_resync_eval_pending_when_snapshot_omits_items() {
    let eval = evaluate_archived_resync_snapshot(
        12,
        ArchivedChatListSnapshot {
            version: 12,
            items: None,
        },
    );
    assert_eq!(eval, ArchivedResyncEval::StillPending);
}

#[test]
fn keeps_resync_state_pending_when_completed_without_items() {
    let mut resync = ArchivedResyncState::new();
    assert!(resync.mark_pending(12, 3).is_some());
    assert!(!resync.complete_with_snapshot(3, 12, false));
    assert_eq!(resync.pending_version(3), Some(12));
    assert!(resync.complete_with_snapshot(3, 12, true));
    assert_eq!(resync.pending_version(3), None);
}

#[test]
fn records_pending_resync_without_spawning_retry_when_follow_up_get_is_in_flight() {
    let mut resync = ArchivedResyncState::new();
    resync.record_pending(12, 5);
    assert_eq!(resync.pending_version(5), Some(12));
    assert_eq!(resync.active_retry_id(5), None);
    assert!(resync.mark_pending(12, 5).is_some());
}

#[test]
fn coalesces_resync_retry_spawn_when_retry_loop_is_already_running() {
    let mut resync = ArchivedResyncState::new();
    let first_id = resync.mark_pending(12, 5).expect("initial retry token");
    assert_eq!(resync.mark_pending(13, 5), None);
    assert_eq!(resync.pending_version(5), Some(13));
    assert_eq!(resync.active_retry_id(5), Some(first_id));
}

#[test]
fn prevents_duplicate_retry_spawn_when_uncancelled_retry_loop_is_still_active() {
    let mut resync = ArchivedResyncState::new();
    let first_id = resync.mark_pending(12, 5).expect("initial retry token");
    assert!(resync.complete_with_snapshot(5, 12, true));
    assert_eq!(resync.pending_version(5), None);
    assert_eq!(resync.mark_pending(13, 5), None);
    assert_eq!(resync.pending_version(5), Some(13));
    assert!(resync.finish_retry_loop(5, first_id));
    assert_eq!(resync.pending_version(5), Some(13));
    assert!(resync.mark_pending(13, 5).is_some());
}

#[test]
fn keeps_resync_pending_when_completed_snapshot_is_older_than_raised_required_version() {
    let mut resync = ArchivedResyncState::new();
    assert!(resync.mark_pending(12, 5).is_some());
    assert_eq!(resync.mark_pending(13, 5), None);
    assert!(!resync.complete_with_snapshot(5, 12, true));
    assert_eq!(resync.pending_version(5), Some(13));
}

#[test]
fn ignores_stale_retry_finish_when_newer_retry_loop_is_active() {
    let mut resync = ArchivedResyncState::new();
    let first_id = resync.mark_pending(12, 5).expect("first retry token");
    assert!(resync.complete_with_snapshot(5, 12, true));
    resync.cancel_active_retry(5);
    let second_id = resync.mark_pending(13, 5).expect("second retry token");
    assert_ne!(first_id, second_id);

    assert!(!resync.finish_retry_loop(5, first_id));
    assert_eq!(resync.active_retry_id(5), Some(second_id));
    assert_eq!(resync.mark_pending(14, 5), None);
}

#[test]
fn cancels_pending_resync_when_activation_generation_changes() {
    let mut resync = ArchivedResyncState::new();
    assert!(resync.mark_pending(12, 5).is_some());
    resync.reset_for_activation(6);
    assert_eq!(resync.pending_version(5), None);
    assert_eq!(resync.pending_version(6), None);
    assert_eq!(resync.active_retry_id(5), None);
    assert_eq!(resync.active_retry_id(6), None);
}

#[test]
fn ignores_stale_record_pending_when_activation_generation_has_advanced() {
    let mut resync = ArchivedResyncState::new();
    let active_id = resync.mark_pending(20, 6).expect("active retry token");
    resync.record_pending(12, 5);
    assert_eq!(resync.pending_version(6), Some(20));
    assert_eq!(resync.active_retry_id(6), Some(active_id));
    assert_eq!(resync.pending_version(5), None);
}

#[test]
fn ignores_stale_mark_pending_when_activation_generation_has_advanced() {
    let mut resync = ArchivedResyncState::new();
    let active_id = resync.mark_pending(20, 6).expect("active retry token");
    assert_eq!(resync.mark_pending(12, 5), None);
    assert_eq!(resync.pending_version(6), Some(20));
    assert_eq!(resync.active_retry_id(6), Some(active_id));
    assert_eq!(resync.pending_version(5), None);
    assert_eq!(resync.active_retry_id(5), None);
}

#[test]
fn ignores_stale_reset_for_activation_when_activation_generation_has_advanced() {
    let mut resync = ArchivedResyncState::new();
    let active_id = resync.mark_pending(20, 6).expect("active retry token");
    resync.reset_for_activation(5);
    assert_eq!(resync.pending_version(6), Some(20));
    assert_eq!(resync.active_retry_id(6), Some(active_id));
}

#[test]
fn rejects_stale_synced_snapshot_in_thread_update_when_ack_version_is_newer() {
    let mut state = ArchivedMembershipState::default();
    let (prev, seq) = state.begin_toggle("10001", false, true);

    assert!(state.apply_thread_updated(
        "10001",
        false,
        true,
        prev,
        seq,
        12,
        Some((vec![item("99999", 0)], 11)),
        true,
    ));
    assert_eq!(state.version, 12);
    assert!(state.is_archived("10001", false));
    assert!(!state.is_archived("99999", false));
}

#[test]
fn suppresses_itemless_list_sync_when_resync_is_pending() {
    assert!(!should_emit_archived_list_sync(10, Some(10), 15, false));
    assert!(!should_emit_archived_list_sync(10, Some(10), 10, false));
    assert!(!should_emit_archived_list_sync(10, Some(10), 9, false));
    assert!(!should_emit_archived_list_sync(0, Some(0), 5, false));

    let mut gui_state = ArchivedMembershipState::default();
    assert!(gui_state.apply_synced_list(Some(vec![item("10001", 0)]), 10));
    if should_emit_archived_list_sync(10, Some(10), 15, false) {
        gui_state.apply_synced_list(None, 15);
    }
    assert_eq!(gui_state.version, 10);
    assert!(gui_state.apply_synced_list(Some(vec![item("10002", 0)]), 12));
    assert_eq!(gui_state.version, 12);
    assert!(gui_state.is_archived("10002", false));
    assert!(!gui_state.is_archived("10001", false));
}

#[test]
fn allows_itemless_list_sync_when_no_resync_is_pending_and_version_is_fresh() {
    assert!(should_emit_archived_list_sync(10, None, 15, false));
    assert!(should_emit_archived_list_sync(10, None, 10, false));
    assert!(!should_emit_archived_list_sync(10, None, 9, false));
    assert!(should_emit_archived_list_sync(0, None, 0, false));
}

#[test]
fn allows_item_bearing_list_sync_when_version_satisfies_current_and_pending_resync() {
    assert!(!should_emit_archived_list_sync(10, Some(12), 11, true));
    assert!(should_emit_archived_list_sync(10, Some(12), 12, true));
    assert!(should_emit_archived_list_sync(10, Some(12), 15, true));
    assert!(!should_emit_archived_list_sync(14, Some(12), 13, true));
    assert!(should_emit_archived_list_sync(14, Some(12), 14, true));
}

// ---------------------------------------------------------------------------
// Inbox tab filter, unread badge, and snapshot version guard
// ---------------------------------------------------------------------------

#[test]
fn includes_archived_threads_in_standard_tabs_when_split_is_disabled() {
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::AllOrPriority,
        false,
        true,
        false,
        true,
        false,
    ));
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::Direct,
        false,
        true,
        false,
        true,
        false,
    ));
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::Groups,
        false,
        true,
        true,
        true,
        false,
    ));
}

#[test]
fn excludes_archived_threads_from_priority_direct_and_groups_when_split_is_enabled() {
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::AllOrPriority,
        true,
        true,
        false,
        false,
        false,
    ));
    assert!(!thread_matches_inbox_filter(
        InboxTabFilter::AllOrPriority,
        true,
        true,
        false,
        true,
        false,
    ));
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::Direct,
        true,
        true,
        false,
        false,
        false,
    ));
    assert!(!thread_matches_inbox_filter(
        InboxTabFilter::Direct,
        true,
        true,
        false,
        true,
        false,
    ));
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::Groups,
        true,
        true,
        true,
        false,
        false,
    ));
    assert!(!thread_matches_inbox_filter(
        InboxTabFilter::Groups,
        true,
        true,
        true,
        true,
        false,
    ));
}

#[test]
fn matches_only_non_hidden_archived_threads_when_other_tab_is_selected() {
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::Other,
        true,
        true,
        false,
        true,
        false,
    ));
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::Other,
        true,
        true,
        true,
        true,
        false,
    ));
    assert!(!thread_matches_inbox_filter(
        InboxTabFilter::Other,
        true,
        true,
        false,
        false,
        false,
    ));
    assert!(!thread_matches_inbox_filter(
        InboxTabFilter::Other,
        true,
        true,
        false,
        true,
        true,
    ));
}

#[test]
fn includes_archived_threads_and_excludes_hidden_other_when_search_query_is_active() {
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::AllOrPriority,
        true,
        false,
        false,
        true,
        false,
    ));
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::Direct,
        true,
        false,
        false,
        true,
        false,
    ));
    assert!(thread_matches_inbox_filter(
        InboxTabFilter::Groups,
        true,
        false,
        true,
        true,
        false,
    ));
    assert!(!thread_matches_inbox_filter(
        InboxTabFilter::Other,
        true,
        false,
        false,
        true,
        true,
    ));
}

#[test]
fn sums_only_non_hidden_archived_unread_counts_when_counting_other_inbox_unread() {
    let threads = vec![
        sample_thread("10001", false, false),
        sample_thread("10002", false, false),
        sample_thread("g90001", true, false),
        sample_thread("10003", false, true),
    ];
    let mut unread = HashMap::new();
    unread.insert("10001".to_string(), 5);
    unread.insert("10002".to_string(), 3);
    unread.insert("g90001".to_string(), 4);
    unread.insert("10003".to_string(), 9);

    let mut archived = HashSet::new();
    archived.insert("10002".to_string());
    archived.insert("g90001".to_string());
    archived.insert("10003".to_string());

    let total = count_other_inbox_unread(&threads, &unread, &archived, |t| t.presentation.hidden);
    assert_eq!(total, 7);
}

#[test]
fn accepts_archived_snapshot_when_version_is_initial_equal_or_newer() {
    assert!(should_apply_archived_list_snapshot(0, 0));
    assert!(should_apply_archived_list_snapshot(0, 15));
    assert!(should_apply_archived_list_snapshot(11, 11));
    assert!(should_apply_archived_list_snapshot(11, 12));
}

#[test]
fn rejects_archived_snapshot_when_version_is_older_than_current() {
    assert!(!should_apply_archived_list_snapshot(11, 10));
    assert!(!should_apply_archived_list_snapshot(11, 0));
}

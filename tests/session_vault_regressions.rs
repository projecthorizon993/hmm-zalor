use serde_json::json;
use zalo_rust::session::{LoginInfo, Session};
use zalo_rust::session_vault::{
    is_vault_envelope, open_session_json, read_session_uin, seal_session_json, VAULT_VERSION,
};

fn synthetic_session() -> Session {
    let mut s = Session::new(false, false, false).expect("create session");
    s.imei = "00000000-0000-4000-8000-000000000001-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into();
    s.secret_key = Some(vec![0x42u8; 32]);
    s.set_zpw_sek("synthetic_sek_secret_token_do_not_expose_12345".into());
    s.login = Some(LoginInfo {
        uin: "1000000000000000001".into(),
        display_name: "User Demo".into(),
        avatar: "https://example.invalid/avatar.png".into(),
        phone: "0900000000".into(),
        send2me_id: "1000000000000000001".into(),
        zpw_enk: "synthetic_enk_value_98765".into(),
        zpw_sek: "synthetic_sek_secret_token_do_not_expose_12345".into(),
    });
    s
}

#[test]
fn save_to_file_encrypts_credentials_and_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session.json");
    let path_str = path.to_string_lossy().to_string();

    let original = synthetic_session();
    original.save_to_file(&path_str).expect("save encrypted session");

    let on_disk = std::fs::read_to_string(&path).expect("read saved file");
    assert!(is_vault_envelope(&on_disk), "session.json must be encrypted vault envelope");
    assert!(!on_disk.contains("synthetic_sek_secret_token_do_not_expose_12345"));
    assert!(!on_disk.contains("synthetic_enk_value_98765"));
    assert!(!on_disk.contains("1000000000000000001"));
    assert!(!on_disk.contains("User Demo"));

    let mut restored = Session::new(false, false, false).expect("create empty session");
    restored.load_from_file(&path_str).expect("decrypt and load session");
    assert_eq!(restored.zpw_sek.as_deref(), original.zpw_sek.as_deref());
    assert_eq!(restored.secret_key, original.secret_key);
    assert_eq!(restored.imei, original.imei);
    assert_eq!(
        restored.login.as_ref().map(|l| l.uin.as_str()),
        Some("1000000000000000001")
    );
    assert_eq!(read_session_uin(&path).as_deref(), Some("1000000000000000001"));
}

#[test]
fn repeated_seals_use_fresh_nonces_and_fail_closed_on_tamper() {
    let plain = json!({
        "zpw_sek": "synthetic_sek_secret",
        "login": { "uin": "1000000000000000002" }
    })
    .to_string();

    let a = String::from_utf8(seal_session_json(plain.as_bytes()).expect("seal a")).unwrap();
    let b = String::from_utf8(seal_session_json(plain.as_bytes()).expect("seal b")).unwrap();
    assert_ne!(a, b, "fresh CSPRNG nonce and DEK must change ciphertext each save");

    let mut env: serde_json::Value = serde_json::from_str(&a).unwrap();
    assert_eq!(env["ctdozlite_vault_v"], VAULT_VERSION);

    let mut bad_ct = env.clone();
    bad_ct["ciphertext_b64"] = json!("AAAA");
    assert!(open_session_json(&bad_ct.to_string()).is_err());

    let mut bad_backend = env.clone();
    bad_backend["backend"] = json!("tampered-backend");
    assert!(open_session_json(&bad_backend.to_string()).is_err());

    env["wrapped_key_b64"] = json!("AAAA");
    assert!(open_session_json(&env.to_string()).is_err());
}

#[test]
fn legacy_plaintext_session_loads_and_upgrades_in_place() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session.json");
    let path_str = path.to_string_lossy().to_string();

    let legacy = json!({
        "imei": "00000000-0000-4000-8000-000000000001-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "computer_name": "TESTHOST",
        "secret_key_b64": "QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=",
        "session_key": null,
        "zpw_sek": "legacy_plain_sek_token_999",
        "login": {
            "uin": "1000000000000000003",
            "display_name": "Legacy User",
            "avatar": "",
            "phone": "",
            "send2me_id": "1000000000000000003",
            "zpw_enk": "legacy_plain_enk",
            "zpw_sek": "legacy_plain_sek_token_999"
        },
        "domains": {
            "auth": "https://wpa.zaloapp.com",
            "wpa_chat": "https://wpa.chat.zalo.me",
            "chat": "https://tt-chat3-wpa.chat.zalo.me",
            "conversation": "https://tt-convers-wpa.chat.zalo.me",
            "friend": "https://tt-friend-wpa.chat.zalo.me",
            "convers_api": "https://tt-convers-wpa.chat.zalo.me",
            "profile": "https://tt-profile-wpa.chat.zalo.me",
            "group": "https://tt-group-wpa.chat.zalo.me",
            "file": "https://tt-files-wpa.chat.zalo.me"
        }
    });
    std::fs::write(&path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();
    assert!(!is_vault_envelope(&std::fs::read_to_string(&path).unwrap()));

    let mut s = Session::new(false, false, false).expect("create session");
    s.load_from_file(&path_str).expect("load legacy plaintext session");
    assert_eq!(s.zpw_sek.as_deref(), Some("legacy_plain_sek_token_999"));

    let upgraded = std::fs::read_to_string(&path).unwrap();
    assert!(is_vault_envelope(&upgraded), "legacy plaintext session must auto-upgrade in place");
    assert!(!upgraded.contains("legacy_plain_sek_token_999"));
    assert!(!upgraded.contains("legacy_plain_enk"));
}

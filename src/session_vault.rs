//! Machine- and OS-user-bound encrypted envelope storage for `session.json` and account snapshots.
//!
//! Prevents offline session theft when `session.json` or `accounts/<uin>.json` is copied off the
//! host or accessed by another OS user. Each save generates a fresh 256-bit data key and 96-bit
//! AES-GCM nonce via OS CSPRNG, encrypts the session JSON with AAD binding the envelope header,
//! and wraps the data key with the platform vault (Windows DPAPI, macOS Keychain, Linux Secret
//! Service / machine-bound fallback).

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use zeroize::Zeroizing;

/// Current encrypted session envelope schema version.
pub const VAULT_VERSION: u32 = 1;

const VAULT_AAD_PREFIX: &str = "ctdozlite-session-vault-v1";
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultEnvelope {
    ctdozlite_vault_v: u32,
    backend: String,
    nonce_b64: String,
    wrapped_key_b64: String,
    ciphertext_b64: String,
}

/// Decrypted session JSON loaded from disk.
pub struct OpenedSession {
    /// Decrypted JSON payload, zeroized on drop.
    pub plaintext: Zeroizing<String>,
    /// `true` when the file on disk was a legacy unencrypted plaintext JSON session.
    pub was_legacy_plaintext: bool,
}

fn fill_csprng(dst: &mut [u8]) -> Result<()> {
    getrandom::fill(dst).map_err(|e| anyhow::anyhow!("OS CSPRNG error: {e}"))
}

fn envelope_aad(backend: &str) -> Vec<u8> {
    format!("{VAULT_AAD_PREFIX}|{backend}").into_bytes()
}

/// Return `true` when `raw` looks like an encrypted ctdozlite session vault envelope.
pub fn is_vault_envelope(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.get("ctdozlite_vault_v").cloned())
        .is_some()
}

/// Encrypt `plaintext_json` into a machine- and OS-user-bound JSON vault envelope.
pub fn seal_session_json(plaintext_json: &[u8]) -> Result<Vec<u8>> {
    let mut dek = Zeroizing::new([0u8; KEY_LEN]);
    fill_csprng(&mut *dek)?;
    let mut nonce = [0u8; NONCE_LEN];
    fill_csprng(&mut nonce)?;

    let (backend, wrapped_key) = wrap_dek(&*dek)?;
    let aad = envelope_aad(&backend);
    let cipher = Aes256Gcm::new_from_slice(&*dek)
        .map_err(|_| anyhow::anyhow!("không khởi tạo được bộ mã hóa AES-256-GCM"))?;
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext_json,
                aad: &aad,
            },
        )
        .map_err(|_| anyhow::anyhow!("không thể mã hóa dữ liệu phiên đăng nhập"))?;

    let envelope = VaultEnvelope {
        ctdozlite_vault_v: VAULT_VERSION,
        backend,
        nonce_b64: B64.encode(nonce),
        wrapped_key_b64: B64.encode(&wrapped_key),
        ciphertext_b64: B64.encode(&ciphertext),
    };
    serde_json::to_vec_pretty(&envelope).context("không thể đóng gói tệp phiên mã hóa")
}

/// Open a persisted session file string, transparently decrypting vault envelopes and flagging
/// legacy plaintext files so callers can upgrade them in place.
pub fn open_session_json(raw: &str) -> Result<OpenedSession> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("tệp phiên đăng nhập rỗng");
    }
    let val: Value = serde_json::from_str(trimmed).context("tệp phiên không phải JSON hợp lệ")?;
    if val.get("ctdozlite_vault_v").is_none() {
        return Ok(OpenedSession {
            plaintext: Zeroizing::new(raw.to_string()),
            was_legacy_plaintext: true,
        });
    }

    let env: VaultEnvelope =
        serde_json::from_value(val).context("cấu trúc tệp phiên mã hóa không hợp lệ")?;
    if env.ctdozlite_vault_v != VAULT_VERSION {
        bail!(
            "phiên bản kho khóa phiên không được hỗ trợ (v{})",
            env.ctdozlite_vault_v
        );
    }

    let nonce = B64
        .decode(env.nonce_b64.trim())
        .context("nonce phiên mã hóa không hợp lệ")?;
    if nonce.len() != NONCE_LEN {
        bail!("độ dài nonce phiên mã hóa không hợp lệ");
    }
    let wrapped_key = B64
        .decode(env.wrapped_key_b64.trim())
        .context("khóa phiên mã hóa không hợp lệ")?;
    let ciphertext = B64
        .decode(env.ciphertext_b64.trim())
        .context("nội dung phiên mã hóa không hợp lệ")?;

    let dek = unwrap_dek(&env.backend, &wrapped_key).context(
        "không thể giải mã phiên trên máy/tài khoản hệ điều hành này — vui lòng đăng nhập lại",
    )?;
    let aad = envelope_aad(&env.backend);
    let cipher = Aes256Gcm::new_from_slice(&*dek)
        .map_err(|_| anyhow::anyhow!("khóa giải mã phiên không hợp lệ"))?;
    let plaintext_bytes = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                anyhow::anyhow!(
                    "dữ liệu phiên đã bị thay đổi hoặc thuộc máy khác — vui lòng đăng nhập lại"
                )
            })?,
    );
    let plaintext_str = String::from_utf8(plaintext_bytes.to_vec())
        .context("nội dung phiên sau giải mã không phải UTF-8")?;
    Ok(OpenedSession {
        plaintext: Zeroizing::new(plaintext_str),
        was_legacy_plaintext: false,
    })
}

/// Read and decrypt a session file into a JSON [`Value`].
pub fn read_session_value(path: &Path) -> Result<Value> {
    let raw = std::fs::read_to_string(path)?;
    let opened = open_session_json(&raw)?;
    serde_json::from_str(opened.plaintext.as_str()).context("không đọc được JSON phiên sau giải mã")
}

/// Extract `/login/uin` from an encrypted or legacy session file without exposing secrets.
pub fn read_session_uin(path: &Path) -> Option<String> {
    let val = read_session_value(path).ok()?;
    val.pointer("/login/uin")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{KEY_LEN, VAULT_AAD_PREFIX};
    use anyhow::{bail, Result};
    use std::ptr::{null, null_mut};
    use zeroize::Zeroizing;

    pub const BACKEND_DPAPI: &str = "dpapi-aes256gcm-v1";
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x01;

    #[repr(C)]
    struct CryptIntegerBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            p_data_in: *const CryptIntegerBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const CryptIntegerBlob,
            pv_reserved: *mut std::ffi::c_void,
            p_prompt_struct: *const std::ffi::c_void,
            dw_flags: u32,
            p_data_out: *mut CryptIntegerBlob,
        ) -> i32;

        fn CryptUnprotectData(
            p_data_in: *const CryptIntegerBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const CryptIntegerBlob,
            pv_reserved: *mut std::ffi::c_void,
            p_prompt_struct: *const std::ffi::c_void,
            dw_flags: u32,
            p_data_out: *mut CryptIntegerBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }

    pub fn wrap_dek(dek: &[u8; KEY_LEN]) -> Result<(String, Vec<u8>)> {
        let mut entropy = VAULT_AAD_PREFIX.as_bytes().to_vec();
        let data_in = CryptIntegerBlob {
            cb_data: dek.len() as u32,
            pb_data: dek.as_ptr() as *mut u8,
        };
        let entropy_blob = CryptIntegerBlob {
            cb_data: entropy.len() as u32,
            pb_data: entropy.as_mut_ptr(),
        };
        let mut data_out = CryptIntegerBlob {
            cb_data: 0,
            pb_data: null_mut(),
        };
        // SAFETY: `data_in` and `entropy_blob` point to valid read buffers for the duration of the
        // call; `data_out` is allocated by DPAPI and freed below via `LocalFree`.
        let ok = unsafe {
            CryptProtectData(
                &data_in,
                null(),
                &entropy_blob,
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut data_out,
            )
        };
        if ok == 0 || data_out.pb_data.is_null() || data_out.cb_data == 0 {
            bail!("Windows DPAPI CryptProtectData thất bại");
        }
        // SAFETY: `data_out.pb_data` is non-null with `cb_data` initialized bytes owned by DPAPI.
        let wrapped = unsafe {
            let slice = std::slice::from_raw_parts(data_out.pb_data, data_out.cb_data as usize);
            let out = slice.to_vec();
            LocalFree(data_out.pb_data.cast());
            out
        };
        Ok((BACKEND_DPAPI.to_string(), wrapped))
    }

    pub fn unwrap_dek(backend: &str, wrapped: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
        if backend != BACKEND_DPAPI {
            bail!("backend kho khóa không khớp trên Windows: {backend}");
        }
        let mut entropy = VAULT_AAD_PREFIX.as_bytes().to_vec();
        let data_in = CryptIntegerBlob {
            cb_data: wrapped.len() as u32,
            pb_data: wrapped.as_ptr() as *mut u8,
        };
        let entropy_blob = CryptIntegerBlob {
            cb_data: entropy.len() as u32,
            pb_data: entropy.as_mut_ptr(),
        };
        let mut data_out = CryptIntegerBlob {
            cb_data: 0,
            pb_data: null_mut(),
        };
        // SAFETY: `data_in` and `entropy_blob` remain valid during the call; DPAPI allocates
        // `data_out.pb_data` which is zeroized and freed via `LocalFree` before returning.
        let ok = unsafe {
            CryptUnprotectData(
                &data_in,
                null_mut(),
                &entropy_blob,
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut data_out,
            )
        };
        if ok == 0 || data_out.pb_data.is_null() {
            bail!("Windows DPAPI CryptUnprotectData từ chối giải mã");
        }
        // SAFETY: `data_out.pb_data` points to `cb_data` valid bytes allocated by DPAPI.
        let plain = unsafe {
            let slice = std::slice::from_raw_parts_mut(data_out.pb_data, data_out.cb_data as usize);
            let copy = Zeroizing::new(slice.to_vec());
            zeroize::Zeroize::zeroize(slice);
            LocalFree(data_out.pb_data.cast());
            copy
        };
        if plain.len() != KEY_LEN {
            bail!("kích thước khóa phiên sau giải mã DPAPI không hợp lệ");
        }
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        key.copy_from_slice(&plain);
        Ok(key)
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use super::{fill_csprng, KEY_LEN, NONCE_LEN, VAULT_AAD_PREFIX};
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use aes_gcm::{Aes256Gcm, Nonce};
    use anyhow::{bail, Result};
    use sha2::{Digest, Sha256};
    use zeroize::Zeroizing;

    const BACKEND_MACHINE: &str = "machine-aes256gcm-v1";
    #[cfg(target_os = "macos")]
    const BACKEND_OS_VAULT: &str = "keychain-aes256gcm-v1";
    #[cfg(not(target_os = "macos"))]
    const BACKEND_OS_VAULT: &str = "secret-service-aes256gcm-v1";

    fn wrap_with_kek(kek: &[u8; KEY_LEN], dek: &[u8; KEY_LEN], backend: &str) -> Result<Vec<u8>> {
        let mut wrap_nonce = [0u8; NONCE_LEN];
        fill_csprng(&mut wrap_nonce)?;
        let cipher = Aes256Gcm::new_from_slice(kek)
            .map_err(|_| anyhow::anyhow!("không khởi tạo được KEK"))?;
        let aad = format!("{VAULT_AAD_PREFIX}|wrap|{backend}");
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&wrap_nonce),
                Payload {
                    msg: dek,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("không thể bọc khóa phiên"))?;
        let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
        out.extend_from_slice(&wrap_nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    fn unwrap_with_kek(
        kek: &[u8; KEY_LEN],
        wrapped: &[u8],
        backend: &str,
    ) -> Result<Zeroizing<[u8; KEY_LEN]>> {
        if wrapped.len() <= NONCE_LEN {
            bail!("dữ liệu bọc khóa quá ngắn");
        }
        let (nonce, ct) = wrapped.split_at(NONCE_LEN);
        let cipher = Aes256Gcm::new_from_slice(kek)
            .map_err(|_| anyhow::anyhow!("không khởi tạo được KEK"))?;
        let aad = format!("{VAULT_AAD_PREFIX}|wrap|{backend}");
        let plain = Zeroizing::new(
            cipher
                .decrypt(
                    Nonce::from_slice(nonce),
                    Payload {
                        msg: ct,
                        aad: aad.as_bytes(),
                    },
                )
                .map_err(|_| anyhow::anyhow!("không thể mở khóa phiên trên máy này"))?,
        );
        if plain.len() != KEY_LEN {
            bail!("kích thước khóa phiên không hợp lệ");
        }
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        key.copy_from_slice(&plain);
        Ok(key)
    }

    fn decode_hex_key(hex_str: &str) -> Option<Zeroizing<[u8; KEY_LEN]>> {
        let s = hex_str.trim();
        if s.len() != KEY_LEN * 2 {
            return None;
        }
        let mut out = Zeroizing::new([0u8; KEY_LEN]);
        for i in 0..KEY_LEN {
            out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(out)
    }

    fn encode_hex_key(bytes: &[u8; KEY_LEN]) -> Zeroizing<String> {
        let mut s = String::with_capacity(KEY_LEN * 2);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        Zeroizing::new(s)
    }

    #[cfg(target_os = "macos")]
    fn load_os_vault_kek() -> Option<Zeroizing<[u8; KEY_LEN]>> {
        let out = std::process::Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                "net.ctdo.ctdozlite.session-vault",
                "-a",
                "master-key-v1",
                "-w",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = Zeroizing::new(String::from_utf8(out.stdout).ok()?);
        decode_hex_key(&text)
    }

    #[cfg(target_os = "macos")]
    fn store_os_vault_kek(kek: &[u8; KEY_LEN]) -> bool {
        let hex = encode_hex_key(kek);
        std::process::Command::new("/usr/bin/security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                "net.ctdo.ctdozlite.session-vault",
                "-a",
                "master-key-v1",
                "-w",
                hex.as_str(),
            ])
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[cfg(not(target_os = "macos"))]
    fn load_os_vault_kek() -> Option<Zeroizing<[u8; KEY_LEN]>> {
        let out = std::process::Command::new("secret-tool")
            .args([
                "lookup",
                "service",
                "ctdozlite-session-vault",
                "account",
                "master-key-v1",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = Zeroizing::new(String::from_utf8(out.stdout).ok()?);
        decode_hex_key(&text)
    }

    #[cfg(not(target_os = "macos"))]
    fn store_os_vault_kek(kek: &[u8; KEY_LEN]) -> bool {
        use std::io::Write;
        let hex = encode_hex_key(kek);
        let Ok(mut child) = std::process::Command::new("secret-tool")
            .args([
                "store",
                "--label=ctdozlite session vault key",
                "service",
                "ctdozlite-session-vault",
                "account",
                "master-key-v1",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(hex.as_bytes());
        }
        child.wait().is_ok_and(|s| s.success())
    }

    fn machine_identity_bytes() -> Result<Vec<u8>> {
        #[cfg(target_os = "macos")]
        let hw_id = {
            let out = std::process::Command::new("/usr/sbin/ioreg")
                .args(["-rd1", "-c", "IOPlatformExpertDevice"])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .unwrap_or_default();
            out.lines()
                .find(|l| l.contains("IOPlatformUUID"))
                .and_then(|l| l.split('"').nth(3))
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        #[cfg(not(target_os = "macos"))]
        let hw_id = std::fs::read_to_string("/etc/machine-id")
            .or_else(|_| std::fs::read_to_string("/var/lib/dbus/machine-id"))
            .unwrap_or_default()
            .trim()
            .to_string();

        // SAFETY: `libc::geteuid()` is a pure, thread-safe POSIX syscall with no preconditions.
        let uid = unsafe { libc::geteuid() };
        let home = std::env::var("HOME").unwrap_or_default();
        if hw_id.is_empty() && home.is_empty() {
            bail!("không xác định được định danh máy cho kho khóa phiên");
        }
        Ok(format!("{hw_id}|{uid}|{home}").into_bytes())
    }

    fn derive_machine_kek() -> Result<Zeroizing<[u8; KEY_LEN]>> {
        let identity = machine_identity_bytes()?;
        let mut h = Sha256::new();
        h.update(b"ctdozlite-machine-kek-v1|");
        h.update(&identity);
        let digest = h.finalize();
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        key.copy_from_slice(&digest);
        Ok(key)
    }

    pub fn wrap_dek(dek: &[u8; KEY_LEN]) -> Result<(String, Vec<u8>)> {
        if let Some(kek) = load_os_vault_kek() {
            let wrapped = wrap_with_kek(&kek, dek, BACKEND_OS_VAULT)?;
            return Ok((BACKEND_OS_VAULT.to_string(), wrapped));
        }
        let mut fresh = Zeroizing::new([0u8; KEY_LEN]);
        if fill_csprng(&mut *fresh).is_ok() && store_os_vault_kek(&fresh) {
            let wrapped = wrap_with_kek(&fresh, dek, BACKEND_OS_VAULT)?;
            return Ok((BACKEND_OS_VAULT.to_string(), wrapped));
        }
        let machine_kek = derive_machine_kek()?;
        let wrapped = wrap_with_kek(&machine_kek, dek, BACKEND_MACHINE)?;
        Ok((BACKEND_MACHINE.to_string(), wrapped))
    }

    pub fn unwrap_dek(backend: &str, wrapped: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
        if backend == BACKEND_OS_VAULT {
            let Some(kek) = load_os_vault_kek() else {
                bail!("không tìm thấy khóa chủ trong kho khóa hệ điều hành");
            };
            return unwrap_with_kek(&kek, wrapped, backend);
        }
        if backend == BACKEND_MACHINE {
            let machine_kek = derive_machine_kek()?;
            return unwrap_with_kek(&machine_kek, wrapped, backend);
        }
        bail!("backend kho khóa không hợp lệ: {backend}");
    }
}

fn wrap_dek(dek: &[u8; KEY_LEN]) -> Result<(String, Vec<u8>)> {
    platform::wrap_dek(dek)
}

fn unwrap_dek(backend: &str, wrapped: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    platform::unwrap_dek(backend, wrapped)
}

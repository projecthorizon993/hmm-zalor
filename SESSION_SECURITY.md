# Session Security Notice

`session.json` stores live authentication credentials, session tokens (`zpw_sek`, `zpw_enk`), encryption keys, and hardware identifiers (IMEI) for your Zalo account.

**Encryption at Rest (`v0.1.7-beta+`):**
- Local session files are encrypted on disk by `session_vault` (Windows DPAPI scoped to the current user; machine/user-bound AEAD key on macOS and Linux) so copying `session.json` to another machine cannot replay your account session.

**Security Requirements:**
- **Never commit** `session.json` to version control (ensure it remains in `.gitignore`).
- **Never share** the file or its contents with anyone or paste it into issue trackers or public chats.
- Never run untrusted code under the same OS user account that holds your active session.
- If your machine or credentials are compromised, log out of Zalo immediately from your mobile app (Settings > Account & Security > Login History / Active Sessions) to invalidate all session keys and cookies.

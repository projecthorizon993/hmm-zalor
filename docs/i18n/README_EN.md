# ctdozlite

**[Tiếng Việt](../../README.md)** · **[English](README_EN.md)** · **[한국어](README_KO.md)** · **[日本語](README_JA.md)** · **[简体中文](README_ZH.md)**

A lightweight, pure **Rust** Zalo Desktop client (`eframe`/`egui` + `ratatui`) communicating directly with Zalo Web/PC APIs and WebSockets — **zero Electron, zero Chromium, zero Node.js**.

- **Quick Links:** [Website](https://ctdozlite.ctdo.net/) · [GitHub Releases](https://github.com/ctdoteam1110/ctdozlite/releases) · [Install Guide](../CAI_DAT.md)
- **Before Opening an Issue:** [Features & Limits](../TINH_NANG.md) · [Known Issues](../DA_BIET.md) · [Troubleshooting](../KHAC_PHUC_SU_CO.md)

![Important Legal Disclaimer & IP Notice](../assets/warning-en.svg)

> [!CAUTION]
> **Disclaimer:** Developed strictly for educational and protocol-interoperability research. **100% non-commercial** (no fees, ads, or telemetry) and **not affiliated with VNG Corporation or Zalo**. Full legal & 72h takedown terms in [Legal & Acknowledgements](#-legal--acknowledgements).

![ctdozlite Native UI on Windows](../assets/demo-windows.png)

---

## ⚡ Performance Snapshot (`v0.1.4`)

| Metric (Windows 11, `--release`) | Official Electron Client | `ctdozlite` (Rust Native) |
| :--- | :--- | :--- |
| **Idle RAM (Working Set)** | 1,800 – 1,975 MB | **~156 MB** *(Private: ~62 – 80 MB, >91% less RAM)* |
| **Background Processes** | 7 processes | **1 single native process** |
| **Cold Window Startup** | 2.5 – 4.0 s | **~0.04 – 0.15 s** |
| **Runtime Dependencies** | Chromium + Node.js | **Pure native binary** (optional `ffmpeg` for video calls) |

---

## ✨ Key Highlights

- **Real-Time Messaging & Rich Media:** 1-on-1, Groups, My Cloud, quote-replies, forwarding, reactions (`❤️` hover bar), Group Polls, UTF-16 `@mention`, `Ctrl+V` clipboard images, Vietnamese sticker auto-suggest, and built-in PDF/Office/CSV preview.
- **Dual Mobile History Sync:** Wasmtime-powered iOS Sync V2 (`libzproto_wasm`) with automatic fallback to Android Sync V1 (RSA-2048 + AES-256 + LZMA2).
- **3-Tier Storage Manager & Multi-Account:** Per-account SQLite WAL (`accounts/<uin>_history.db`), separated **Media / Cache / System** storage breakdown, one-click cache cleanup, and storage folder relocation.
- **4-Digit PIN App Lock & System Tray:** Quick lock (`Ctrl+L`), idle/sleep auto-lock, redacted notifications, and native Windows/Linux system tray support.
- **Pure Rust 1-on-1 VoIP:** Native signaling, ZRTP handshake, `cpal` + `opus` audio, and H.264 RTP/RTCP video calls.
- **GUI + TUI + Automation:** Desktop `egui` (Dark/Light) or terminal `ratatui` UI, local REST/MCP JSON-RPC 2.0 server, Rhai scripts, scheduled messages, and 2-way Telegram ↔ Zalo bridge.

---

## 📥 Installation & Quick Start

Download prebuilt packages from **[GitHub Releases](https://github.com/ctdoteam1110/ctdozlite/releases)**:

| OS | Package | Quick Start |
| :--- | :--- | :--- |
| **Windows** | `.exe` Setup / Portable `.exe` | Run installer or launch `ctdozlite.exe` directly |
| **macOS** | `.dmg` (`arm64`, `x86_64`, Universal) | Mount `.dmg` and drag `ctdozlite.app` to `/Applications` |
| **Linux** | `.deb`, `.rpm`, `.AppImage`, `.tar.gz` | Install via `apt`/`dnf` or `chmod +x` and run `.AppImage` |

| CLI Command | Description |
| :--- | :--- |
| `ctdozlite --gui` | Launch desktop GUI *(default)* |
| `ctdozlite --tui --qr` | Launch Terminal UI and request login QR immediately |
| `ctdozlite --data-dir <PATH> --gui` | Use a custom folder for session, DB, media, and cache |
| `ctdozlite --logout` | Clear saved local session and exit |

<details>
<summary><b>🛠️ Build from Source (Rust 1.75+ & CMake 3.15+)</b></summary>

```bash
git clone https://github.com/ctdoteam1110/ctdozlite.git
cd ctdozlite
CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo build --release --locked --bin ctdozlite
```
</details>

---

## 🔒 Security & Data Privacy

![Security Warning — Session Credentials & Privacy](../assets/security-en.svg)

> [!CAUTION]
> - **Protect [`SESSION_SECURITY.md`](../../SESSION_SECURITY.md):** `session.json` stores live tokens (`zpw_sek`, `zpw_enk`, IMEI) granting immediate session access. **Never share, attach to Issues, or commit** `session.json`, `*.db`, `app_settings.json`, or `*.log`. If exposed, revoke the session immediately from Zalo Mobile (*Settings → Account & Security → Login History*).
> - **Local-First Privacy:** By default, `ctdozlite` connects only to official Zalo endpoints. Chat content is sent externally **only** if you explicitly enable the **AI Assistant** or **Telegram Bridge**.

---

## 🏆 Key Contributors

| Contributor | GitHub | Key Contributions |
| :--- | :--- | :--- |
| **TIPC1110** | [@TIPC1110](https://github.com/TIPC1110) | Core architecture, VoIP engine, `egui` shell, Contacts/Feed, App Lock, 3-tier Storage Manager & releases |
| **Đỗ Trung Thành** | [@thanhdo1110](https://github.com/thanhdo1110) | Modular GUI, Atom One Dark, MCP/REST API, Message Scheduler, Auto-Updater & 25+ Issue fixes |
| **Thuong Tin** | [@thuongtin](https://github.com/thuongtin) | 10 PRs: `--data-dir`, macOS helpers, atomic session, media cache, updater, message identity & quote jump |
| **Community Core** | [@cuongdm75](https://github.com/cuongdm75) · [@Fin12n](https://github.com/Fin12n) · [@hoanglong149](https://github.com/hoanglong149) · [@ngxccc](https://github.com/ngxccc) · [@TraiNguyenVan](https://github.com/TraiNguyenVan) · [@ducseul](https://github.com/ducseul) · [@gr219](https://github.com/gr219) · [@GrootTheDeveloper](https://github.com/GrootTheDeveloper) · [@minhngoc2512](https://github.com/minhngoc2512) · [@Leoaxo098](https://github.com/Leoaxo098) · [@ziq3](https://github.com/ziq3) | Wasmtime Sync V2, TUI LLM Agent, Telegram bridge, quote/forward/file cards, Linux IME, multi-account, Tray, Twemoji & Polls |

👉 Full hall of fame (**117+ contributors**): **[Contributors Wall](https://ctdozlite.ctdo.net/contributors.html)**.

---

## 🙏 Legal & Acknowledgements

We thank **VNG Corporation** and the **Zalo** team for building the platform serving millions of users.

- **Independent Reimplementation & Trademarks:** Written from scratch in Rust via static protocol study for interoperability research. We claim no rights to the `Zalo` name/logo (used descriptively only) and redistribute no Zalo binaries in releases.
- **Third-Party Assets:** UI test stickers in `src/assets/ami_fat_cat/` belong to their respective owners and will be **removed immediately** upon request. The legacy `web-bundle/` directory has been removed from this repository.
- **72-Hour Takedown Commitment:** Legitimate requests from VNG Corporation, Zalo representatives, or rights holders via **GitHub Issues** or maintainer email will receive a response and action within **72 hours**.

## 📜 License

Dual-licensed under **[MIT](../../LICENSE-MIT) OR [Apache-2.0](../../LICENSE-APACHE)** for educational and systems-engineering research.

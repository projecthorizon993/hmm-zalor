# ctdozlite

**[Tiếng Việt](../../README.md)** · **[English](README_EN.md)** · **[한국어](README_KO.md)** · **[日本語](README_JA.md)** · **[简体中文](README_ZH.md)**

ElectronやChromiumを一切使わず、純**Rust**（`eframe`/`egui` + `ratatui`）でZalo Web/PC APIおよびWebSocketと直接通信する超軽量デスクトップクライアントです。

- **クイックリンク:** [公式サイト](https://ctdozlite.ctdo.net/) · [GitHub Releases](https://github.com/ctdoteam1110/ctdozlite/releases) · [導入ガイド](../CAI_DAT.md)
- **Issue作成前の確認:** [機能と制限](../TINH_NANG.md) · [既知の問題](../DA_BIET.md) · [トラブルシューティング](../KHAC_PHUC_SU_CO.md)

![重要なお知らせ — 免責事項および知的財産権](../assets/warning-ja.svg)

> [!CAUTION]
> **免責事項:** 本プロジェクトは学習およびプロトコル互換性研究のみを目的とした**完全非営利のオープンソース**であり、**VNG Corporation および Zalo とは一切関係ありません**。72時間以内の削除対応方針は[法的事項と謝辞](#-法的事項と謝辞)をご覧ください。

![Windows上のctdozliteネイティブUI](../assets/demo-windows.png)

---

## ⚡ パフォーマンス比較 (`v0.1.4`)

| 指標 (Windows 11, `--release`) | 公式 Electron 版 | `ctdozlite` (Rust Native) |
| :--- | :--- | :--- |
| **待機時 RAM (Working Set)** | 1,800 – 1,975 MB | **約 156 MB** *(Private: 約 62–80 MB、91%以上削減)* |
| **常駐プロセス数** | 7 プロセス | **単一ネイティブプロセス (1個)** |
| **ウィンドウ起動時間** | 2.5 – 4.0 秒 | **約 0.04 – 0.15 秒** |
| **ランタイム依存** | Chromium + Node.js | **純ネイティブバイナリ**（ビデオ通話のみ `ffmpeg` 任意） |

---

## ✨ 主な特徴

- **リアルタイムチャット＆メディア:** 1対1・グループ・My Cloud、引用返信、転送、リアクション、グループ投票（Polls）、UTF-16 `@メンション`、`Ctrl+V` 画像貼り付け、スタンプ候補表示、PDF/Office/CSV 内蔵プレビュー。
- **デュアル履歴同期 (Sync V2 / V1):** Wasmtime による iOS Sync V2（`libzproto_wasm`）と Android Sync V1（RSA-2048 + AES-256 + LZMA2）の自動フォールバック。
- **3層ストレージ管理＆マルチアカウント:** アカウント別 SQLite WAL（`accounts/<uin>_history.db`）、**メディア / キャッシュ / システム**容量の可視化・一括削除・保存先フォルダ移動。
- **4桁PINロック＆システムトレイ:** クイックロック（`Ctrl+L`）、アイドル/スリープ時の自動ロック、通知内容の秘匿、Windows/Linux トレイ常駐。
- **純Rust製 VoIP ＆ デュアルUI:** ZRTP・Opus音声・H.264映像通話、GUI（`egui`）/ TUI（`ratatui`）、ローカル REST/MCP サーバー、Rhai スクリプト、Telegram 双方向ブリッジ。

---

## 📥 インストールと使い方

**[GitHub Releases](https://github.com/ctdoteam1110/ctdozlite/releases)** から各OS向けのビルド済みパッケージを入手できます:

| OS | パッケージ | 導入手順 |
| :--- | :--- | :--- |
| **Windows** | `.exe` インストーラー / ポータブル `.exe` | インストーラー実行、または `ctdozlite.exe` を直接起動 |
| **macOS** | `.dmg` (`arm64`, `x86_64`, Universal) | `.dmg` を開き `ctdozlite.app` を `/Applications` へコピー |
| **Linux** | `.deb`, `.rpm`, `.AppImage`, `.tar.gz` | パッケージ導入、または `chmod +x` 後に `.AppImage` を実行 |

| 主な CLI オプション | 説明 |
| :--- | :--- |
| `ctdozlite --gui` | デスクトップ GUI で起動 *(デフォルト)* |
| `ctdozlite --tui --qr` | ターミナル UI で起動しログイン QR を表示 |
| `ctdozlite --data-dir <PATH> --gui` | セッション・DB・メディア・キャッシュの保存先を指定 |
| `ctdozlite --logout` | 保存済みセッションを削除して終了 |

<details>
<summary><b>🛠️ ソースコードからビルド (Rust 1.75+ & CMake 3.15+)</b></summary>

```bash
git clone https://github.com/ctdoteam1110/ctdozlite.git
cd ctdozlite
CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo build --release --locked --bin ctdozlite
```
</details>

---

## 🔒 セキュリティとプライバシー

![セキュリティ警告 — セッション鍵とローカルデータ保護](../assets/security-ja.svg)

> [!CAUTION]
> - **セッション鍵の厳重管理 ([`SESSION_SECURITY.md`](../../SESSION_SECURITY.md)):** `session.json` には再認証なしでアカウントへアクセスできる `zpw_sek` / `zpw_enk` が含まれます。`session.json`、`*.db`、`app_settings.json`、`*.log` を**絶対に共有・Issue添付・Gitコミットしないでください**。漏洩時はスマホ版 Zalo から直ちにセッションを解除してください。
> - **ローカルファースト設計:** デフォルトの通信先は公式 Zalo サーバーのみです。**AIアシスタント**や **Telegram ブリッジ**をご自身で有効化した場合に限り、指定先へデータが送信されます。

---

## 🏆 主な貢献者 (Key Contributors)

| 貢献者 | GitHub | 主な貢献内容 |
| :--- | :--- | :--- |
| **TIPC1110** | [@TIPC1110](https://github.com/TIPC1110) | コア設計、VoIPエンジン、`egui` 基盤、連絡先/フィード、PINロック、3層ストレージ管理、リリース |
| **Đỗ Trung Thành** | [@thanhdo1110](https://github.com/thanhdo1110) | モジュラーGUI、Atom One Dark、MCP/REST API、予約送信、自動更新、25件以上のIssue修正 |
| **Thuong Tin** | [@thuongtin](https://github.com/thuongtin) | 10件のPR: `--data-dir`、macOSヘルパー、アトミック保存、メディアキャッシュ、メッセージID重複排除 |
| **コミュニティ主要貢献者** | [@cuongdm75](https://github.com/cuongdm75) · [@Fin12n](https://github.com/Fin12n) · [@hoanglong149](https://github.com/hoanglong149) · [@ngxccc](https://github.com/ngxccc) · [@TraiNguyenVan](https://github.com/TraiNguyenVan) · [@ducseul](https://github.com/ducseul) · [@gr219](https://github.com/gr219) · [@GrootTheDeveloper](https://github.com/GrootTheDeveloper) · [@minhngoc2512](https://github.com/minhngoc2512) · [@Leoaxo098](https://github.com/Leoaxo098) · [@ziq3](https://github.com/ziq3) | Wasmtime Sync V2、TUI LLMエージェント、Telegram連携、ファイルカード/転送、Linux IME、マルチアカウント、トレイ、Twemoji＆投票 |

👉 全 **117名以上の貢献者一覧**: **[Contributors Wall](https://ctdozlite.ctdo.net/contributors.html)**。

---

## 🙏 法的事項と謝辞

数千万人のユーザーを支えるプラットフォームを構築された **VNG Corporation** および **Zalo** 開発チームに深く敬意と感謝を表します。

- **独自実装と商標について:** すべてのコードはプロトコル互換性研究のため Rust でゼロから記述されており、リリース物に Zalo の固有バイナリは含まれません。`Zalo` の名称は互換対象を示す記述的用途にのみ使用しています。
- **第三者素材および72時間以内の対応:** テスト用スタンプ `src/assets/ami_fat_cat/` は権利者の要請があり次第直ちに削除し（旧 `web-bundle/` ディレクトリはリポジトリから完全削除済み）、VNG/Zalo や権利者からの正当な要請には **72時間以内に回答・対応**します。

## 📜 ライセンス

学習およびシステムエンジニアリング研究目的のもと、**[MIT](../../LICENSE-MIT) OR [Apache-2.0](../../LICENSE-APACHE)** のデュアルライセンスで配布されています。

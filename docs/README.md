# Tài liệu kỹ thuật ctdozlite

**[Trang chính (README gốc)](../README.md)** · **[English](i18n/README_EN.md)** · **[한국어](i18n/README_KO.md)** · **[日本語](i18n/README_JA.md)** · **[简体中文](i18n/README_ZH.md)**

![Cảnh báo miễn trừ trách nhiệm & an toàn](assets/warning-vi.svg)

![Cảnh báo bảo mật khóa phiên & dữ liệu](assets/security-vi.svg)

> [!CAUTION]
> Tuyệt đối không đính kèm `session.json`, `*.db`, `app_settings.json`, `*.log` hoặc tin nhắn/UID thật vào GitHub Issues hay Pull Requests (xem [`SESSION_SECURITY.md`](../SESSION_SECURITY.md) & [`AGENTS.md`](../AGENTS.md)).

---

## 📚 Danh mục tài liệu người dùng & kiến trúc

| Tài liệu | Nội dung |
| :--- | :--- |
| [Ghi chú v0.1.6](../CHANGELOG.md#016---2026-12-08) | Nhập sao lưu, hộp thư Ưu tiên/Khác, tối ưu RAM/ảnh/UI và lưu ý CDN 14 ngày |
| [0. Tính năng & giới hạn](TINH_NANG.md) | Trạng thái hoạt động thực tế của từng tính năng kèm Issue theo dõi |
| [0b. Đã biết](DA_BIET.md) | Danh sách lỗi đã biết *(tự sinh từ GitHub Issues — không sửa tay)* |
| [1. Cài đặt](CAI_DAT.md) | Cài đặt trên Windows, macOS, Linux; kiểm tra SHA-256 & gỡ cài đặt |
| [2. Hướng dẫn sử dụng](HUONG_DAN_SU_DUNG.md) | Cờ CLI, thao tác GUI (`egui`), phím tắt TUI (`ratatui`) |
| [3. Kiến trúc hệ thống](KIEN_TRUC_HE_THONG.md) | Phân tách luồng UI / Tokio worker, đồng bộ Dual Sync & SQLite WAL |
| [4. Đặc tả giao thức](GIAO_THUC_ZALO.md) | `ParamCipher v2`, `PasswordCipher`, `signkey` MD5 & mã hóa AES |
| [5. Xử lý sự cố](KHAC_PHUC_SU_CO.md) | Giải thích mã lỗi máy chủ (`18012`, `18060`, `18022`, `600`, `429`...) |
| [6. Danh sách kiểm chứng](FEATURE_CHECKLIST.md) | Checklist cổng invariants (`R1`–`R8`), đăng nhập, media & bảo mật |
| [7. Cầu nối Telegram ↔ Zalo](CAU_TELEGRAM_ZALO.md) | Cấu hình đồng bộ tin nhắn hai chiều giữa Telegram Bot và Zalo |

---

## 🛡️ Tiêu chuẩn kỹ thuật (`docs/standards/`)

Quy chuẩn bắt buộc cho mọi thay đổi mã nguồn (tóm tắt nhanh tại [`AGENTS.md`](../AGENTS.md)):

| Tiêu chuẩn | Nội dung |
| :--- | :--- |
| [Security & Crypto](standards/security-and-cryptography.md) | Bảo vệ `session.json`, khóa mã hóa, phân quyền tệp & logging an toàn |
| [Testing & Fixtures](standards/testing-and-fixtures.md) | Chỉ đặt test trong `tests/`, dùng `:memory:` DB & dữ liệu giả định |
| [Concurrency](standards/concurrency-and-locking.md) | Giao tiếp kênh UI/worker, thứ tự khóa & chống treo luồng |
| [Database](standards/database-and-migrations.md) | Lược đồ SQLite, `PRAGMA user_version` & migration an toàn |
| [API & Errors](standards/api-design-and-error-handling.md) | Endpoint Zalo, xử lý `error_code`, retry & IPC cục bộ |
| [Code Comments](standards/code-comment-taxonomy.md) · [Domain Docs](standards/domain-docs.md) | Quy ước chú thích `INV-N`, `SAFETY`, `GLOSSARY.md` & [`docs/adr/`](adr/) |
| [Issue Tracker](standards/issue-tracker.md) · [Git Flow](standards/git-flow-and-pr-matrix.md) | Quy trình Issue, nhánh, Conventional Commits & cổng PR |

---

## 🛠️ Dựng trang tài liệu tĩnh (`mdBook`)

```bash
cargo install mdbook --locked   # cài một lần
./scripts/build-docs.sh         # sinh DA_BIET.md + xuất site ra book/index.html
```

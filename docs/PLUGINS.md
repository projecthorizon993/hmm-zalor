# Plugin system (loader & receiver)

`ctdozlite` nạp **plugin** là các script **Rhai** chạy trong sandbox, từ thư mục:

- Mặc định: `<data-dir>/plugins/` (xem `--print-data-dir`)
- Override: `ctdozlite --gui --plugins-dir D:\my-plugins`

File plugin là `*.rhai`. Khi đang chạy, worker tự **hot-reload** mỗi khi file thay đổi
(xóa file = gỡ plugin). Plugin lỗi 3 lần liên tiếp sẽ bị tắt cho tới khi sửa file.

## Manifest (dòng đầu của file)

```rhai
# @plugin name=auto-hello version=0.1.0 description=... enabled=true
```

- `name` mặc định lấy từ tên file. `enabled=false` để tắt tạm mà không xóa file.

## Receiver: event `ev`

Mỗi khi có tin nhắn mới (WebSocket live hoặc poll), worker gọi `PluginBus::emit` và
mọi plugin đang bật chạy với biến:

| Biến | Kiểu | Ý nghĩa |
| --- | --- | --- |
| `ev` | map | sự kiện: `kind` (`"message"`), `thread_id`, `thread_name`, `is_group`, `msg_id`, `sender`, `text`, `ts`, `outgoing` |
| `plugin_name` | string | tên plugin (từ manifest) |

## Host functions (API mà plugin được dùng)

| Hàm | Trả về | Ý nghĩa |
| --- | --- | --- |
| `log(msg)` | unit | ghi log vào ring buffer của bus |
| `send_text(thread_id, text)` | bool | xếp hàng gửi tin (tối đa 2000 ký tự, 5 action/lần chạy) |
| `send_sticker(thread_id, sticker_id, cate_id, sticker_type)` | bool | xếp hàng gửi sticker |
| `kv_get(key)` / `kv_set(key, val)` | string / bool | KV riêng của plugin, lưu trong SQLite của account hiện tại |
| `get_messages(thread_id, limit)` | array | lịch sử tin local (tối đa 200) |
| `now_day()` | string | ngày local `YYYY-MM-DD` |

**An toàn:** plugin **không có** network, không đọc/ghi file, không `import`/`eval`;
giới hạn ~100k operations và 5 giây mỗi lần chạy. Mọi hành động đi qua `WorkerCmd`
chuẩn của worker — plugin không bao giờ đụng trực tiếp vào session/socket.

## Ví dụ

Xem `plugins/examples/auto-hello.rhai` và `plugins/examples/keyword-alert.rhai`.
Copy vào `<data-dir>/plugins/` để bật:

```powershell
ctdozlite --print-data-dir   # lấy data dir
Copy-Item plugins\examples\*.rhai <data-dir>\plugins\
```

## Thêm host function mới (cho tính năng tiếp theo)

1. Đăng ký hàm trong `build_engine()` ở `src/plugins.rs` (theo pattern của `send_text`).
2. Nếu hàm cần tạo action mới, thêm biến thể vào `PluginAction` và xử lý trong
   `feed_plugins()` ở `src/gui/worker.rs` (map sang `WorkerCmd` tương ứng).
3. Viết test trong `tests/plugin_loader_regressions.rs`.

Lưu ý: mọi host đều phải đi qua đường chuẩn (params → `ParamCipher v2` → `signkey`
→ cookie), không hardcode host ở ngoài `src/endpoints.rs`.

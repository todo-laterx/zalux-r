# Thiết kế `zalux-r` CLI (tìm kiếm & điều khiển nhanh)

Tài liệu này mô tả thiết kế gọn nhẹ, đa nền tảng và an toàn cho CLI của **Zalux** (`zalux-r`), phục vụ terminal và các launcher như **Look**, Raycast, Alfred.

## 1. Các lệnh đã hỗ trợ (PR #287)

| Lệnh | Alias | Mô tả |
| --- | --- | --- |
| `zalux-r show [--profile <id>]` | `s`, `focus` | Đưa cửa sổ Zalux đang chạy lên trước |
| `zalux-r open <id> [--profile <id>]` | `o` | Mở thẳng một cuộc trò chuyện/nhóm qua `tray::request_open_thread` |
| `zalux-r status [--json]` | `st` | Liệt kê hồ sơ và trạng thái chạy (`pid`, `unread`, `in_call`) |
| `zalux-r quit [--profile <id>]` | `q`, `stop` | Đóng tiến trình Zalux đang chạy |
| `zalux-r help` | `h` | Hiển thị hướng dẫn |

## 2. Thiết kế `search` & `unread` (PR tiếp theo)

### Cú pháp
```bash
zalux-r search <query> [--limit N] [--json] [--profile <id>]
# Alias ngắn: zalux-r find <query>

zalux-r unread [--limit N] [--json] [--profile <id>]
# Alias ngắn: zalux-r u
```

### Nguyên tắc bảo mật & kiến trúc
Theo `AGENTS.md`:
- Dữ liệu chat cục bộ được **mã hoá SQLCipher + OS Keyring**, vì vậy CLI **không** đọc trực tiếp file SQLite trên đĩa.
- CLI chỉ giao tiếp với **tiến trình Zalux đang chạy** qua IPC cục bộ riêng theo từng hồ sơ:
  - **Linux / macOS:** Unix domain socket sẵn có (`zalux-r.sock` / `zalux-r-<profile>.sock`, mode `0600`).
  - **Windows:** Named Pipe cục bộ theo hồ sơ (`\\.\pipe\zalux-r-<profile>`), chỉ cho phép tài khoản hiện tại.
- Chỉ đọc **danh sách hội thoại/nhóm đã có sẵn trong `AppStore`** (không tìm tài khoản ẩn, không vượt quyền riêng tư, không gửi tin nhắn tự động).

### Giao thức JSON 1 dòng (Request–Response)

Request tìm kiếm:
```json
{"cmd":"search","query":"nhom dev","limit":10}
```

Request xem danh sách chưa đọc:
```json
{"cmd":"unread","limit":20}
```

Response từ tiến trình Zalux:
```json
{
  "ok": true,
  "results": [
    {"id":"123456789","name":"Nhóm Dev","kind":"group","unread":3,"preview":"Đẩy bản mới lên rồi"},
    {"id":"987654321","name":"Nguyễn Văn A","kind":"user","unread":1,"preview":"Gặp nhau 3h nhé"}
  ]
}
```

- Giới hạn `limit` mặc định `10` cho `search`, `20` cho `unread` (tối đa `50`).
- Timeout đọc/ghi `500ms`, không bao giờ chặn luồng UI chính.
- Sau khi chọn kết quả, launcher gọi `zalux-r cli open <id>` để nhảy thẳng vào đúng cuộc trò chuyện.

## 3. Tích hợp với Look (`~/.look/sources/zalux.toml`)

```toml
[zalux-open]
name    = "Open Zalux"
aliases = ["zalux"]
icon    = "💬"
do      = ['"C:\Users\ethan\AppData\Local\Programs\Zalux\zalux-r.exe" show']
```

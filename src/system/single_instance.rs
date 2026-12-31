//! Cơ chế chống mở trùng ứng dụng theo từng hồ sơ (per-profile single-instance guard + IPC)
//! thuần Rust đa nền tảng:
//! - **Linux / macOS:** Unix domain socket cục bộ riêng theo từng hồ sơ:
//!   - `"default"`: `<runtime_or_root_dir>/zalux-r.sock` (tương thích ngược 100%)
//!   - `<id>`: `<runtime_or_root_dir>/zalux-r-<id>.sock`
//!   - Hỗ trợ lệnh `SHOW`, `QUIT` và `RELEASE_CAMERA` giữa các cửa sổ Zalux.
//! - **Windows:** Win32 Named Mutex + 3 Named Events (`SHOW`, `QUIT`, `RELEASE_CAMERA`)
//!   tách namespace theo từng hồ sơ.
//!
//! Có thể tắt khi test/debug nhiều bản song song bằng `ZALUX_ALLOW_MULTI_INSTANCE=1`.

use tracing::{debug, info};
use zalo_app::profile::{DEFAULT_PROFILE_ID, active_profile_id};

/// Tóm tắt gọn một hội thoại giữ **trong RAM** để CLI (`search` / `unread`) truy vấn
/// qua IPC cục bộ mà không bao giờ ghi dữ liệu chat dạng rõ xuống đĩa.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CliThreadSummary {
    pub id: String,
    pub name: String,
    pub alias: String,
    pub kind: String,
    pub unread: i64,
    pub preview: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CliQueryResponse {
    pub ok: bool,
    pub results: Vec<CliThreadSummary>,
}

fn cli_threads_slot() -> &'static std::sync::RwLock<Vec<CliThreadSummary>> {
    static SLOT: std::sync::OnceLock<std::sync::RwLock<Vec<CliThreadSummary>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::RwLock::new(Vec::new()))
}

/// Cập nhật bản chụp danh sách hội thoại trong RAM cho các truy vấn CLI `search` / `unread`.
pub fn update_cli_threads_snapshot(items: Vec<CliThreadSummary>) {
    if let Ok(mut guard) = cli_threads_slot().write() {
        *guard = items;
    }
}

/// Lọc hội thoại trong RAM theo từ khóa (tên/biệt danh/ID) và giới hạn `limit`.
pub fn query_cli_search(query: &str, limit: usize) -> Vec<CliThreadSummary> {
    let q = query.trim().to_lowercase();
    let max = limit.clamp(1, 50);
    let Ok(guard) = cli_threads_slot().read() else {
        return Vec::new();
    };
    guard
        .iter()
        .filter(|t| {
            q.is_empty()
                || t.name.to_lowercase().contains(&q)
                || t.alias.to_lowercase().contains(&q)
                || t.id.contains(&q)
        })
        .take(max)
        .cloned()
        .collect()
}

/// Lấy danh sách hội thoại có tin nhắn chưa đọc (`unread > 0`) trong RAM.
pub fn query_cli_unread(limit: usize) -> Vec<CliThreadSummary> {
    let max = limit.clamp(1, 50);
    let Ok(guard) = cli_threads_slot().read() else {
        return Vec::new();
    };
    guard
        .iter()
        .filter(|t| t.unread > 0)
        .take(max)
        .cloned()
        .collect()
}

/// Gửi truy vấn `search` hoặc `unread` tới tiến trình Zalux đang chạy qua IPC cục bộ.
pub fn send_query_to_profile(
    profile_id: &str,
    line: &str,
) -> Result<Vec<CliThreadSummary>, String> {
    #[cfg(unix)]
    {
        use std::io::{Read as _, Write as _};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let sock_path = unix_socket_path_for(profile_id);
        let mut stream = UnixStream::connect(&sock_path)
            .map_err(|_| format!("Hồ sơ '{profile_id}' chưa chạy."))?;
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        stream
            .write_all(format!("{}\n", line.trim()).as_bytes())
            .map_err(|e| format!("Không gửi được lệnh IPC: {e}"))?;
        let _ = stream.flush();
        let mut resp = String::new();
        stream
            .read_to_string(&mut resp)
            .map_err(|e| format!("Không đọc được phản hồi IPC: {e}"))?;
        let parsed: CliQueryResponse = serde_json::from_str(resp.trim())
            .map_err(|e| format!("Phản hồi IPC không hợp lệ: {e}"))?;
        Ok(parsed.results)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read as _, Write as _};
        use std::net::TcpStream;
        use std::time::Duration;

        let Some(addr) = read_windows_query_addr(profile_id) else {
            return Err(format!("Hồ sơ '{profile_id}' chưa chạy."));
        };
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500))
            .map_err(|_| format!("Hồ sơ '{profile_id}' chưa chạy."))?;
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        stream
            .write_all(format!("{}\n", line.trim()).as_bytes())
            .map_err(|e| format!("Không gửi được lệnh IPC: {e}"))?;
        let _ = stream.flush();
        let mut resp = String::new();
        stream
            .read_to_string(&mut resp)
            .map_err(|e| format!("Không đọc được phản hồi IPC: {e}"))?;
        let parsed: CliQueryResponse = serde_json::from_str(resp.trim())
            .map_err(|e| format!("Phản hồi IPC không hợp lệ: {e}"))?;
        Ok(parsed.results)
    }
}

/// Xử lý một dòng truy vấn `SEARCH <limit> <query>` hoặc `UNREAD <limit>` thành JSON 1 dòng.
fn handle_cli_query_line(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    let payload = if let Some(rest) = trimmed.strip_prefix("SEARCH ") {
        let mut parts = rest.splitn(2, ' ');
        let limit = parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(10);
        let query = parts.next().unwrap_or("");
        CliQueryResponse {
            ok: true,
            results: query_cli_search(query, limit),
        }
    } else if let Some(rest) = trimmed.strip_prefix("UNREAD") {
        let limit = rest.trim().parse::<usize>().unwrap_or(20);
        CliQueryResponse {
            ok: true,
            results: query_cli_unread(limit),
        }
    } else {
        return None;
    };
    serde_json::to_string(&payload).ok()
}

#[cfg(target_os = "windows")]
fn windows_query_port_path(profile_id: &str) -> Option<std::path::PathBuf> {
    let root = zalo_app::root_data_dir().ok()?;
    Some(zalo_app::profile::profile_data_dir(&root, profile_id).join("cli-query.port"))
}

#[cfg(target_os = "windows")]
fn read_windows_query_addr(profile_id: &str) -> Option<std::net::SocketAddr> {
    let path = windows_query_port_path(profile_id)?;
    let raw = std::fs::read_to_string(path).ok()?;
    let port: u16 = raw.trim().parse().ok()?;
    Some(std::net::SocketAddr::from(([127, 0, 0, 1], port)))
}

#[cfg(target_os = "windows")]
fn start_windows_query_server(profile_id: &str) {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::time::Duration;

    let Ok(listener) = TcpListener::bind(("127.0.0.1", 0)) else {
        return;
    };
    let Ok(local_addr) = listener.local_addr() else {
        return;
    };
    if let Some(path) = windows_query_port_path(profile_id) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, local_addr.port().to_string());
    }
    let _ = std::thread::Builder::new()
        .name(format!("zalux-cli-q-{profile_id}"))
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut stream) = incoming else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
                let mut buf = [0u8; 512];
                let n = stream.read(&mut buf).unwrap_or(0);
                let cmd = std::str::from_utf8(&buf[..n]).unwrap_or("");
                if let Some(json) = handle_cli_query_line(cmd) {
                    let _ = stream.write_all(format!("{json}\n").as_bytes());
                    let _ = stream.flush();
                }
            }
        });
}

/// Lệnh điều khiển gửi tới một tiến trình hồ sơ Zalux đang chạy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileIpcCmd {
    Show,
    Quit,
    ReleaseCamera,
}

impl ProfileIpcCmd {
    #[cfg(unix)]
    fn wire_line(self) -> &'static [u8] {
        match self {
            Self::Show => b"SHOW\n",
            Self::Quit => b"QUIT\n",
            Self::ReleaseCamera => b"RELEASE_CAMERA\n",
        }
    }
}

/// Giữ tài nguyên khoá single-instance sống xuyên suốt vòng đời tiến trình hồ sơ.
pub struct InstanceGuard {
    #[cfg(unix)]
    socket_path: Option<std::path::PathBuf>,
    /// Exclusive flock trên `<socket>.lock` giữ suốt vòng đời tiến trình (Unix):
    /// triệt tiêu race double-launch giữa kiểm tra kết nối và `bind`.
    #[cfg(unix)]
    _lock_file: Option<std::fs::File>,
    #[cfg(target_os = "windows")]
    _mutex_handle: usize,
    #[cfg(target_os = "windows")]
    _event_show: usize,
    #[cfg(target_os = "windows")]
    _event_quit: usize,
    #[cfg(target_os = "windows")]
    _event_release_cam: usize,
    #[cfg(target_os = "windows")]
    _event_stop: usize,
    #[cfg(target_os = "windows")]
    ipc_thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if let Some(p) = self.socket_path.take() {
            let _ = std::fs::remove_file(p);
        }
        zalo_app::profile::release_live_marker();
        super::tray::notify_shared_state_changed();
    }
}

#[cfg(target_os = "windows")]
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::SetEvent;
        // Signal dừng + join luồng IPC TRƯỚC khi đóng handle: luồng đang
        // `WaitForMultipleObjects` trên các event này, đóng handle trước khi
        // luồng dùng xong là UB (`STATUS_INVALID_HANDLE`).
        if self._event_stop != 0 {
            unsafe {
                let _ = SetEvent(self._event_stop as _);
            }
        }
        if let Some(handle) = self.ipc_thread.take() {
            let _ = handle.join();
        }
        unsafe {
            for h in [
                self._event_stop,
                self._event_release_cam,
                self._event_quit,
                self._event_show,
                self._mutex_handle,
            ] {
                if h != 0 {
                    let _ = CloseHandle(h as _);
                }
            }
        }
        zalo_app::profile::release_live_marker();
        super::tray::notify_shared_state_changed();
    }
}

/// Tên tệp socket Unix cho từng hồ sơ (`default` giữ nguyên `zalux-r.sock`).
pub fn unix_socket_filename(profile_id: &str) -> String {
    let clean = profile_id.trim();
    if clean.is_empty() || clean == DEFAULT_PROFILE_ID {
        "zalux-r.sock".to_string()
    } else {
        format!("zalux-r-{clean}.sock")
    }
}

/// Trần độ dài đường dẫn Unix socket an toàn (macOS `SUN_LEN` = 104B, Linux = 108B):
/// giữ ở mức ≤ 96 byte để tương thích cả hai hệ.
#[cfg(unix)]
pub(crate) const UNIX_SOCKET_PATH_MAX: usize = 96;

#[cfg(unix)]
fn uid_tag() -> String {
    // Linux: `/proc/self/loginuid` (không cần thêm crate libc vào bin crate).
    if let Ok(raw) = std::fs::read_to_string("/proc/self/loginuid") {
        let t = raw.trim();
        if !t.is_empty() && t != "4294967295" {
            return t.to_string();
        }
    }
    if let Ok(u) = std::env::var("UID") {
        let t = u.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    if let Ok(u) = std::env::var("USER") {
        let t = u.trim();
        if !t.is_empty()
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return t.to_string();
        }
    }
    "user".to_string()
}

/// Thư mục IPC riêng theo UID trong thư mục tạm hệ thống (mode `0700` trên Unix),
/// thay fallback `/tmp/zalux-r` dùng chung trước đây.
#[cfg(unix)]
fn private_ipc_temp_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("zalux-{}", uid_tag()));
    use std::os::unix::fs::DirBuilderExt as _;
    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir);
    dir
}

#[cfg(unix)]
fn hashed_socket_filename(profile_id: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(profile_id.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("z-{hex}.sock")
}

/// Chọn đường dẫn socket Unix sao cho độ dài toàn đường dẫn ≤ [`UNIX_SOCKET_PATH_MAX`]:
/// ưu tiên `base/<tên thường>`; quá dài → thư mục `0700` theo UID trong temp;
/// vẫn dài → tên socket băm 16 hex SHA-256 của `profile_id` (`z-<hash16>.sock`).
#[cfg(unix)]
pub(crate) fn unix_socket_path_with_base(
    base: &std::path::Path,
    profile_id: &str,
) -> std::path::PathBuf {
    let candidate = base.join(unix_socket_filename(profile_id));
    if candidate.as_os_str().len() <= UNIX_SOCKET_PATH_MAX {
        return candidate;
    }
    let fallback = private_ipc_temp_dir().join(unix_socket_filename(profile_id));
    if fallback.as_os_str().len() <= UNIX_SOCKET_PATH_MAX {
        return fallback;
    }
    let hashed = private_ipc_temp_dir().join(hashed_socket_filename(profile_id));
    if hashed.as_os_str().len() <= UNIX_SOCKET_PATH_MAX {
        return hashed;
    }
    std::env::temp_dir().join(hashed_socket_filename(profile_id))
}

/// Tên các đối tượng đồng bộ Win32 theo từng hồ sơ (`default` giữ nguyên tương thích ngược).
#[allow(dead_code)]
pub fn windows_sync_names(profile_id: &str) -> (String, String, String, String) {
    let clean = profile_id.trim();
    if clean.is_empty() || clean == DEFAULT_PROFILE_ID {
        (
            "Local\\ZaluxSingleInstanceMutex_v1".to_string(),
            "Local\\ZaluxShowMainEvent_v1".to_string(),
            "Local\\ZaluxQuitEvent_v1".to_string(),
            "Local\\ZaluxReleaseCamEvent_v1".to_string(),
        )
    } else {
        (
            format!("Local\\ZaluxSingleInstanceMutex_v1_{clean}"),
            format!("Local\\ZaluxShowMainEvent_v1_{clean}"),
            format!("Local\\ZaluxQuitEvent_v1_{clean}"),
            format!("Local\\ZaluxReleaseCamEvent_v1_{clean}"),
        )
    }
}

/// Tìm đối số CLI đầu tiên là link mời nhóm `zalo.me/g/<code>` (#239) và trả về
/// dạng chuẩn hoá `https://zalo.me/g/<code>`; `None` nếu không có đối số nào khớp.
pub fn extract_group_invite_cli_arg<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .find_map(|a| crate::api::canonical_group_invite_link(a.as_ref()))
}

/// Phân tích lệnh IPC `OPEN_LINK <url>` (#239); trả về link đã cắt khoảng trắng
/// ở hai đầu nếu dòng bắt đầu bằng `OPEN_LINK `, ngược lại `None`.
pub fn parse_open_link_command(raw: &str) -> Option<String> {
    let link = raw.trim().strip_prefix("OPEN_LINK ")?.trim();
    if link.is_empty() {
        None
    } else {
        Some(link.to_string())
    }
}

/// Thử chiếm quyền instance duy nhất cho hồ sơ hiện tại (`active_profile_id()`):
/// - `Some(guard)`: tiến trình này là instance duy nhất của hồ sơ — giữ `guard` sống đến khi thoát.
/// - `None`: hồ sơ này đã có cửa sổ đang chạy và vừa nhận lệnh `SHOW`; caller nên thoát gọn.
pub fn acquire_or_activate() -> Option<InstanceGuard> {
    acquire_or_activate_with_link(None)
}

/// Như [`acquire_or_activate`], nhưng khi đã có tiến trình chạy cùng hồ sơ và
/// `link` là `Some` (link mời nhóm trích từ CLI, #239) thì chuyển tiếp link đó
/// tới tiến trình đang chạy (Unix: lệnh `OPEN_LINK <url>` qua socket; Windows:
/// tệp `pending-link.txt` + event SHOW) thay vì chỉ kích hoạt cửa sổ.
pub fn acquire_or_activate_with_link(link: Option<&str>) -> Option<InstanceGuard> {
    let profile_id = active_profile_id();
    if std::env::var("ZALUX_ALLOW_MULTI_INSTANCE").ok().as_deref() == Some("1")
        || crate::selftest::is_headless_self_test()
    {
        return Some(InstanceGuard {
            #[cfg(unix)]
            socket_path: None,
            #[cfg(unix)]
            _lock_file: None,
            #[cfg(target_os = "windows")]
            _mutex_handle: 0,
            #[cfg(target_os = "windows")]
            _event_show: 0,
            #[cfg(target_os = "windows")]
            _event_quit: 0,
            #[cfg(target_os = "windows")]
            _event_release_cam: 0,
            #[cfg(target_os = "windows")]
            _event_stop: 0,
            #[cfg(target_os = "windows")]
            ipc_thread: None,
        });
    }

    let guard = {
        #[cfg(unix)]
        {
            acquire_unix(profile_id, link)
        }
        #[cfg(target_os = "windows")]
        {
            acquire_windows(profile_id, link)
        }
        #[cfg(not(any(unix, target_os = "windows")))]
        {
            let _ = link;
            Some(InstanceGuard {})
        }
    }?;

    if let Ok(root) = zalo_app::root_data_dir() {
        let _ = zalo_app::profile::acquire_live_marker(&root, profile_id);
        let reg = zalo_app::profile::load_registry(&root);
        let entry = reg.profiles.into_iter().find(|p| p.id == profile_id);
        let status = zalo_app::profile::RuntimeStatus {
            profile_id: profile_id.to_string(),
            pid: std::process::id(),
            display_name: entry
                .as_ref()
                .map(|e| e.display_name.clone())
                .unwrap_or_default(),
            uid: entry.map(|e| e.uid).unwrap_or_default(),
            unread: 0,
            in_call: false,
            updated_ms: 0,
        };
        let _ = zalo_app::profile::write_runtime_status(&root, &status);
    }

    Some(guard)
}

/// Phân tích lệnh IPC `OPEN_THREAD <thread_id>`; trả về `thread_id` đã cắt khoảng
/// trắng nếu hợp lệ, ngược lại `None`.
pub fn parse_open_thread_command(raw: &str) -> Option<String> {
    let id = raw.trim().strip_prefix("OPEN_THREAD ")?.trim();
    if id.is_empty() || id.len() > 128 || id.chars().any(char::is_whitespace) {
        None
    } else {
        Some(id.to_string())
    }
}

/// Gửi yêu cầu mở thẳng một hội thoại (`thread_id`) tới hồ sơ đang chạy.
pub fn send_open_thread_to_profile(profile_id: &str, thread_id: &str) -> bool {
    let clean = thread_id.trim();
    if clean.is_empty() || clean.len() > 128 || clean.chars().any(char::is_whitespace) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let sock_path = unix_socket_path_for(profile_id);
        let Ok(mut stream) = UnixStream::connect(&sock_path) else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let line = format!("OPEN_THREAD {clean}\n");
        if stream.write_all(line.as_bytes()).is_err() {
            return false;
        }
        let _ = stream.flush();
        true
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(path) = pending_thread_path(profile_id) {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let tmp = path.with_extension("txt.tmp");
            if std::fs::write(&tmp, clean).is_ok() {
                if std::fs::rename(&tmp, &path).is_err() {
                    let _ = std::fs::remove_file(&path);
                    let _ = std::fs::rename(&tmp, &path);
                }
            }
        }
        send_command_to_profile(profile_id, ProfileIpcCmd::Show)
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = (profile_id, clean);
        false
    }
}

/// Đường dẫn tệp chuyển tiếp `thread_id` trên Windows.
#[cfg(target_os = "windows")]
fn pending_thread_path(profile_id: &str) -> Option<std::path::PathBuf> {
    let root = zalo_app::root_data_dir().ok()?;
    Some(zalo_app::profile::profile_data_dir(&root, profile_id).join("pending-thread.txt"))
}

/// Đọc + xoá `thread_id` chờ trong `pending-thread.txt` nếu có và hợp lệ.
#[cfg(target_os = "windows")]
fn take_pending_thread(profile_id: &str) -> Option<String> {
    let path = pending_thread_path(profile_id)?;
    let raw = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let id = raw.trim();
    if id.is_empty() || id.len() > 128 || id.chars().any(char::is_whitespace) {
        None
    } else {
        Some(id.to_string())
    }
}

/// Gửi lệnh điều khiển (`Show` / `Quit` / `ReleaseCamera`) tới một hồ sơ đang chạy.
/// Trả `true` nếu kết nối và gửi tín hiệu thành công tới tiến trình đang sống.
pub fn send_command_to_profile(profile_id: &str, cmd: ProfileIpcCmd) -> bool {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let sock_path = unix_socket_path_for(profile_id);
        let Ok(mut stream) = UnixStream::connect(&sock_path) else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        if stream.write_all(cmd.wire_line()).is_err() {
            return false;
        }
        let _ = stream.flush();
        true
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};

        let (_, ev_show, ev_quit, ev_rel_cam) = windows_sync_names(profile_id);
        let target = match cmd {
            ProfileIpcCmd::Show => ev_show,
            ProfileIpcCmd::Quit => ev_quit,
            ProfileIpcCmd::ReleaseCamera => ev_rel_cam,
        };
        let wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
        let ev = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide.as_ptr()) };
        if ev.is_null() {
            return false;
        }
        let ok = unsafe { SetEvent(ev) != 0 };
        unsafe {
            let _ = CloseHandle(ev);
        }
        ok
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = (profile_id, cmd);
        false
    }
}

#[cfg(unix)]
pub(crate) fn ipc_base_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = std::path::PathBuf::from(dir);
        if p.is_dir() {
            return p;
        }
    }
    let dir = zalo_app::root_data_dir().unwrap_or_else(|_| private_ipc_temp_dir());
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(unix)]
fn unix_socket_path_for(profile_id: &str) -> std::path::PathBuf {
    unix_socket_path_with_base(&ipc_base_dir(), profile_id)
}

/// Chuẩn hoá + kiểm tra link trong lệnh `OPEN_LINK`: chỉ chấp nhận link mời
/// nhóm qua [`crate::api::canonical_group_invite_link`], trả dạng canonical.
#[cfg(unix)]
fn validated_open_link(cmd: &str) -> Option<String> {
    let link = parse_open_link_command(cmd)?;
    crate::api::canonical_group_invite_link(&link)
}

#[cfg(unix)]
fn dispatch_ipc_command(raw: &str) {
    let cmd = raw.trim();
    if let Some(thread_id) = parse_open_thread_command(cmd) {
        super::tray::request_show_main();
        super::tray::request_open_thread(thread_id);
        return;
    }
    if parse_open_link_command(cmd).is_some() {
        // Chỉ chuyển tiếp link mời nhóm đã chuẩn hoá (phòng thủ: tiến trình gửi
        // có thể bị giả mạo cục bộ) rồi mới đẩy tới luồng UI (#239).
        if let Some(canon) = validated_open_link(cmd) {
            super::tray::request_show_main();
            super::tray::request_open_link(canon);
        }
        return;
    }
    if cmd.is_empty() || cmd.eq_ignore_ascii_case("SHOW") {
        super::tray::request_show_main();
    } else if cmd.eq_ignore_ascii_case("QUIT") {
        super::tray::request_quit();
    } else if cmd.eq_ignore_ascii_case("RELEASE_CAMERA") {
        super::tray::request_release_camera();
    }
}

#[cfg(unix)]
fn acquire_unix(profile_id: &str, link: Option<&str>) -> Option<InstanceGuard> {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::Duration;

    let sock_path = unix_socket_path_for(profile_id);

    // 1) Nếu đã có tiến trình của đúng hồ sơ này đang lắng nghe → gửi lệnh SHOW
    //    (hoặc OPEN_LINK kèm link mời nhóm, #239) và thoát gọn.
    if let Ok(mut stream) = UnixStream::connect(&sock_path) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let sent = match link {
            Some(link) => {
                let line = format!("OPEN_LINK {link}\n");
                stream.write_all(line.as_bytes()).is_ok()
            }
            None => stream.write_all(ProfileIpcCmd::Show.wire_line()).is_ok(),
        };
        let _ = stream.flush();
        let _ = sent;
        info!(
            "[single-instance] Đã gửi tín hiệu kích hoạt tới hồ sơ '{profile_id}' đang chạy"
        );
        return None;
    }

    // 2) Exclusive flock trên `<socket>.lock` TRƯỚC khi dọn + bind và giữ trong
    //    `InstanceGuard` suốt vòng đời: triệt tiêu race double-launch (tiến trình
    //    khác đang khởi động giữ flock nhưng chưa bind socket kịp để connect).
    let lock_path = {
        let mut s = sock_path.clone().into_os_string();
        s.push(".lock");
        std::path::PathBuf::from(s)
    };
    let mut lock_opts = std::fs::OpenOptions::new();
    lock_opts.create(true).read(true).write(true).truncate(false);
    lock_opts.mode(0o600);
    let lock_file = match lock_opts.open(&lock_path) {
        Ok(f) => f,
        Err(_) => {
            return Some(InstanceGuard {
                socket_path: None,
                _lock_file: None,
            });
        }
    };
    let lock_guard: Option<std::fs::File> = match lock_file.try_lock() {
        Ok(()) => Some(lock_file),
        Err(std::fs::TryLockError::WouldBlock) => {
            // Tiến trình đầu đang khởi động chưa kịp bind socket: chờ ngắn tối đa
            // ~200ms (5 × 40ms) để chuyển tiếp `OPEN_LINK` / `SHOW` thay vì rơi mất.
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(40));
                if let Ok(mut stream) = UnixStream::connect(&sock_path) {
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                    let _ = match link {
                        Some(link) => stream.write_all(format!("OPEN_LINK {link}\n").as_bytes()),
                        None => stream.write_all(ProfileIpcCmd::Show.wire_line()),
                    };
                    let _ = stream.flush();
                    break;
                }
            }
            info!("[single-instance] Hồ sơ '{profile_id}' đang khởi động ở tiến trình khác");
            return None;
        }
        Err(_) => None,
    };

    // 3) Không kết nối được (socket cũ mồ côi sau crash) → dọn và bind mới.
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener = match UnixListener::bind(&sock_path) {
        Ok(l) => l,
        Err(e) => {
            debug!(
                "[single-instance] Không bind được socket {:?}: {e} — bỏ qua guard",
                sock_path
            );
            return Some(InstanceGuard {
                socket_path: None,
                _lock_file: lock_guard,
            });
        }
    };
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));

    std::thread::Builder::new()
        .name(format!("zalux-ipc-{profile_id}"))
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut stream) = incoming else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
                // 512 byte để chứa trọn dòng `OPEN_LINK <url>` / `SEARCH <limit> <query>`.
                let mut buf = [0u8; 512];
                let n = stream.read(&mut buf).unwrap_or(0);
                let cmd = std::str::from_utf8(&buf[..n]).unwrap_or("").trim();
                if let Some(json) = handle_cli_query_line(cmd) {
                    let _ = stream.write_all(format!("{json}\n").as_bytes());
                    let _ = stream.flush();
                } else {
                    dispatch_ipc_command(cmd);
                }
            }
        })
        .ok();

    Some(InstanceGuard {
        socket_path: Some(sock_path),
        _lock_file: lock_guard,
    })
}

/// Đường dẫn tệp chuyển tiếp link mời nhóm trên Windows (#239):
/// `<profile_data_dir>/pending-link.txt` (chỉ chứa URL đã chuẩn hoá, không secret).
#[cfg(target_os = "windows")]
fn pending_link_path(profile_id: &str) -> Option<std::path::PathBuf> {
    let root = zalo_app::root_data_dir().ok()?;
    Some(zalo_app::profile::profile_data_dir(&root, profile_id).join("pending-link.txt"))
}

/// Đọc + xoá link chờ trong `pending-link.txt` nếu có và hợp lệ (#239).
#[cfg(target_os = "windows")]
fn take_pending_link(profile_id: &str) -> Option<String> {
    let path = pending_link_path(profile_id)?;
    let raw = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    crate::api::canonical_group_invite_link(raw.trim())
}

#[cfg(target_os = "windows")]
fn acquire_windows(profile_id: &str, link: Option<&str>) -> Option<InstanceGuard> {
    use std::ptr;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent,
        WaitForMultipleObjects,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let (mutex_s, show_s, quit_s, rel_cam_s) = windows_sync_names(profile_id);
    let mutex_name = to_wide(&mutex_s);
    let show_name = to_wide(&show_s);
    let quit_name = to_wide(&quit_s);
    let rel_cam_name = to_wide(&rel_cam_s);

    let mutex = unsafe { CreateMutexW(ptr::null(), 1, mutex_name.as_ptr()) };
    if mutex.is_null() {
        debug!("[single-instance] CreateMutexW thất bại — bỏ qua guard");
        return Some(InstanceGuard {
            _mutex_handle: 0,
            _event_show: 0,
            _event_quit: 0,
            _event_release_cam: 0,
            _event_stop: 0,
            ipc_thread: None,
        });
    }

    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already_exists {
        // Chuyển tiếp link mời nhóm qua tệp chờ trước khi bật event SHOW (#239):
        // listener phía tiến trình đang chạy sẽ đọc + xoá tệp rồi mở preview.
        if let Some(link) = link {
            if let Some(path) = pending_link_path(profile_id) {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                // Ghi `.tmp` rồi `rename` (atomic) sang `pending-link.txt` để
                // tiến trình đang chạy không bao giờ đọc nửa dòng link.
                let tmp = path.with_extension("txt.tmp");
                if std::fs::write(&tmp, link).is_ok() {
                    let mut renamed = false;
                    for attempt in 0..3 {
                        if std::fs::rename(&tmp, &path).is_ok() {
                            renamed = true;
                            break;
                        }
                        if attempt < 2 {
                            std::thread::sleep(std::time::Duration::from_millis(15));
                        }
                    }
                    if !renamed {
                        let _ = std::fs::remove_file(&path);
                        let _ = std::fs::rename(&tmp, &path);
                    }
                }
            }
        }
        let ev = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, show_name.as_ptr()) };
        if !ev.is_null() {
            unsafe {
                let _ = SetEvent(ev);
                let _ = CloseHandle(ev);
            }
        }
        unsafe {
            let _ = CloseHandle(mutex);
        }
        info!("[single-instance] Đã kích hoạt cửa sổ hồ sơ '{profile_id}' đang chạy sẵn");
        return None;
    }

    let ev_show = unsafe { CreateEventW(ptr::null(), 0, 0, show_name.as_ptr()) };
    let ev_quit = unsafe { CreateEventW(ptr::null(), 0, 0, quit_name.as_ptr()) };
    let ev_rel_cam = unsafe { CreateEventW(ptr::null(), 0, 0, rel_cam_name.as_ptr()) };
    // Event dừng riêng để `Drop` signal + join luồng IPC trước khi đóng handle.
    let stop_name_s = if profile_id.is_empty() || profile_id == DEFAULT_PROFILE_ID {
        "Local\\ZaluxIpcStopEvent_v1".to_string()
    } else {
        format!("Local\\ZaluxIpcStopEvent_v1_{profile_id}")
    };
    let stop_name = to_wide(&stop_name_s);
    let ev_stop = unsafe { CreateEventW(ptr::null(), 0, 0, stop_name.as_ptr()) };
    start_windows_query_server(profile_id);
    let ipc_thread = if !ev_show.is_null()
        && !ev_quit.is_null()
        && !ev_rel_cam.is_null()
        && !ev_stop.is_null()
    {
        let h_show = ev_show as usize;
        let h_quit = ev_quit as usize;
        let h_rel = ev_rel_cam as usize;
        let h_stop = ev_stop as usize;
        let profile_id_owned = profile_id.to_string();
        std::thread::Builder::new()
            .name(format!("zalux-ipc-{profile_id}"))
            .spawn(move || loop {
                let handles: [HANDLE; 4] = [
                    h_show as HANDLE,
                    h_quit as HANDLE,
                    h_rel as HANDLE,
                    h_stop as HANDLE,
                ];
                let r = unsafe { WaitForMultipleObjects(4, handles.as_ptr(), 0, INFINITE) };
                if r == WAIT_OBJECT_0 {
                    super::tray::request_show_main();
                    // Link mời nhóm chuyển tiếp qua pending-link.txt (#239).
                    if let Some(link) = take_pending_link(&profile_id_owned) {
                        super::tray::request_open_link(link);
                    }
                    if let Some(thread_id) = take_pending_thread(&profile_id_owned) {
                        super::tray::request_open_thread(thread_id);
                    }
                } else if r == WAIT_OBJECT_0 + 1 {
                    super::tray::request_quit();
                    break;
                } else if r == WAIT_OBJECT_0 + 2 {
                    super::tray::request_release_camera();
                } else {
                    // Stop event (`Drop`) hoặc lỗi chờ: dừng lặng, không hệt như QUIT.
                    break;
                }
            })
            .ok()
    } else {
        None
    };

    Some(InstanceGuard {
        _mutex_handle: mutex as usize,
        _event_show: ev_show as usize,
        _event_quit: ev_quit as usize,
        _event_release_cam: ev_rel_cam as usize,
        _event_stop: ev_stop as usize,
        ipc_thread,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_and_mutex_names_isolate_profiles_and_preserve_default() {
        assert_eq!(unix_socket_filename("default"), "zalux-r.sock");
        assert_eq!(unix_socket_filename("profile-2"), "zalux-r-profile-2.sock");
        assert_eq!(unix_socket_filename("work"), "zalux-r-work.sock");

        let (m0, s0, q0, r0) = windows_sync_names("default");
        assert_eq!(m0, "Local\\ZaluxSingleInstanceMutex_v1");
        assert_eq!(s0, "Local\\ZaluxShowMainEvent_v1");
        assert_eq!(q0, "Local\\ZaluxQuitEvent_v1");
        assert_eq!(r0, "Local\\ZaluxReleaseCamEvent_v1");

        let (m2, s2, q2, r2) = windows_sync_names("profile-2");
        assert_ne!(m0, m2);
        assert_ne!(s0, s2);
        assert_ne!(q0, q2);
        assert_ne!(r0, r2);
        assert!(m2.ends_with("_profile-2"));
    }

    #[test]
    fn extract_group_invite_cli_arg_finds_first_group_link() {
        assert_eq!(
            extract_group_invite_cli_arg([
                "zalux-r",
                "--autostart",
                "https://zalo.me/g/abc123",
                "https://example.com/other",
            ]),
            Some("https://zalo.me/g/abc123".into())
        );
        assert_eq!(
            extract_group_invite_cli_arg(["zalux-r", "zalo.me/g/raw9?from=chat"]),
            Some("https://zalo.me/g/raw9".into())
        );
        assert_eq!(
            extract_group_invite_cli_arg(["zalux-r", "--minimized", "https://example.com/x"]),
            None
        );
        assert_eq!(extract_group_invite_cli_arg(Vec::<String>::new()), None);
    }

    #[cfg(unix)]
    #[test]
    fn validated_open_link_rejects_empty_and_evil_codes() {
        assert_eq!(validated_open_link("OPEN_LINK https://zalo.me/g/?evil"), None);
        assert_eq!(validated_open_link("OPEN_LINK https://zalo.me/g/"), None);
        assert_eq!(
            validated_open_link("OPEN_LINK https://evil.example/g/abc"),
            None
        );
        assert_eq!(
            validated_open_link("OPEN_LINK https://zalo.me/g/abc123"),
            Some("https://zalo.me/g/abc123".to_string())
        );
        assert_eq!(
            validated_open_link("OPEN_LINK zalo.me/g/abc123?utm=x"),
            Some("https://zalo.me/g/abc123".to_string())
        );
        // Dispatch với input xấu: không panic, không chuyển tiếp link.
        dispatch_ipc_command("OPEN_LINK https://zalo.me/g/?evil");
        dispatch_ipc_command("OPEN_LINK https://zalo.me/g/");
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_path_never_exceeds_safe_len() {
        let long_base = std::path::PathBuf::from(format!("/tmp/{}", "a".repeat(120)));
        let profile32 = "p".repeat(32);
        let p = unix_socket_path_with_base(&long_base, &profile32);
        assert!(
            p.as_os_str().len() <= UNIX_SOCKET_PATH_MAX,
            "path quá dài: {:?} ({} byte)",
            p,
            p.as_os_str().len()
        );
        // Base ngắn: giữ nguyên đường dẫn tương thích cũ.
        assert_eq!(
            unix_socket_path_with_base(std::path::Path::new("/tmp"), "profile-2"),
            std::path::PathBuf::from("/tmp/zalux-r-profile-2.sock")
        );
        assert_eq!(
            unix_socket_path_with_base(std::path::Path::new("/tmp"), "default"),
            std::path::PathBuf::from("/tmp/zalux-r.sock")
        );
    }

    #[test]
    fn parse_open_link_command_only_accepts_open_link_lines() {
        assert_eq!(
            parse_open_link_command("OPEN_LINK https://zalo.me/g/abc123\n"),
            Some("https://zalo.me/g/abc123".into())
        );
        assert_eq!(
            parse_open_link_command("  OPEN_LINK https://zalo.me/g/abc123  "),
            Some("https://zalo.me/g/abc123".into())
        );
        assert_eq!(parse_open_link_command("SHOW"), None);
        assert_eq!(parse_open_link_command("OPEN_LINK "), None);
        assert_eq!(parse_open_link_command(""), None);
    }
}

//! `zalux-r --mcp`: tiến trình nhỏ mà trợ lý AI chạy. Chỉ chuyển byte giữa stdin/stdout và socket của
//! app đang mở; không đọc CSDL, Keychain hay phiên Zalo.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use super::server::HELLO;
use super::TOKEN_ENV;

pub fn requested() -> bool {
    std::env::args_os().nth(1).is_some_and(|a| a == "--mcp")
}

/// Trả mã thoát của tiến trình.
pub fn run() -> i32 {
    // Chỉ chọn socket của hồ sơ, không ghi gì vào danh sách hồ sơ.
    let profile = crate::system::profiles::parse_profile_arg_from(std::env::args())
        .and_then(|id| id.map_or(Ok(()), |id| zalo_app::profile::init_active_profile(&id).map(|_| ())));
    if let Err(msg) = profile {
        eprintln!("zalux mcp: {msg}");
        return 1;
    }
    let token = std::env::var(TOKEN_ENV).unwrap_or_default();
    match connect(&super::server::socket_path(), token.trim()) {
        Ok(stream) => {
            pump(stream);
            0
        }
        Err(msg) => {
            eprintln!("zalux mcp: {msg}");
            1
        }
    }
}

pub(super) fn connect(path: &Path, token: &str) -> Result<UnixStream, String> {
    if token.is_empty() || token.contains(['\n', '\r']) {
        return Err(format!(
            "thiếu {TOKEN_ENV}, hãy sao chép lại lệnh kết nối trong Zalux / missing {TOKEN_ENV}, copy the connect command from Zalux again"
        ));
    }
    let mut stream = UnixStream::connect(path).map_err(|_| {
        "Zalux chưa mở hoặc chưa bật Trợ lý AI trong Cài đặt > Riêng tư / Zalux is not running, or AI access is off in Settings > Privacy".to_string()
    })?;
    let io_err = |e: io::Error| format!("{e}");
    // App có thể trả `BUSY` rồi đóng ngay, khi đó hai lệnh này lỗi nhưng câu trả lời vẫn đọc được.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.write_all(format!("{HELLO}{token}\n").as_bytes());
    // Đọc đúng từng byte để không nuốt mất phần giao thức MCP phía sau.
    let mut reply = Vec::new();
    let mut byte = [0u8; 1];
    while reply.len() < 16 && stream.read(&mut byte).map_err(io_err)? == 1 && byte[0] != b'\n' {
        reply.push(byte[0]);
    }
    let refused = match reply.as_slice() {
        b"OK" => None,
        b"BUSY" => Some("đang có quá nhiều trợ lý AI kết nối, hãy đóng bớt / too many AI assistants are connected, close some first"),
        _ => Some("mã kết nối đã đổi, hoặc Zalux chưa đăng nhập đúng tài khoản. Hãy sao chép lại lệnh kết nối trong Zalux / the connection code changed, or Zalux is not logged in to that account. Copy the connect command from Zalux again"),
    };
    if let Some(msg) = refused {
        return Err(msg.into());
    }
    stream.set_read_timeout(None).map_err(io_err)?;
    Ok(stream)
}

/// Chạy tới khi app đóng kết nối, hoặc trợ lý AI đóng stdin và app đã trả lời xong.
fn pump(stream: UnixStream) {
    if let Ok(mut to_app) = stream.try_clone() {
        std::thread::spawn(move || {
            copy_flushed(&mut io::stdin().lock(), &mut to_app);
            let _ = to_app.shutdown(Shutdown::Write);
        });
        copy_flushed(&mut &stream, &mut io::stdout().lock());
    }
}

fn copy_flushed(from: &mut impl Read, to: &mut impl Write) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if to.write_all(&buf[..n]).and_then(|_| to.flush()).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shim_explains_missing_token_and_closed_app() {
        let nowhere = Path::new("/nonexistent/zalux-mcp.sock");
        assert!(connect(nowhere, "").unwrap_err().contains(TOKEN_ENV));
        assert!(connect(nowhere, "abc").unwrap_err().contains("Zalux"));
    }
}

//! Cầu MCP: cho trợ lý AI trên máy này đọc các hội thoại người dùng đã chọn (chỉ đọc).
//!
//! `trợ lý AI -> zalux-r --mcp (shim) -> Unix socket -> app đang mở -> CSDL trên máy`.
//! Không mở cổng mạng, không gọi máy chủ Zalo và không đưa cookie hay phiên đăng nhập ra ngoài.

mod access;
mod clock;
mod insight;
mod server;
pub mod shim;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{App, Entity};

use crate::api;
use crate::app::{spawn_bg, AppStore};
use crate::i18n::t;
use access::{Backend, Gate, GateState};

const TOKEN_ENV: &str = "ZALUX_MCP_TOKEN";

static GATE: Gate = Gate::closed();

struct LiveBackend;

impl Backend for LiveBackend {
    fn epoch(&self) -> (u64, u64) {
        (api::current_session_gen(), api::mcp_db().current_db_gen())
    }

    fn db(&self) -> &zalo_app::db::Db {
        api::mcp_db()
    }

    fn saved_path(&self, chat_id: &str, url: &str) -> Option<String> {
        api::mcp_saved_path(chat_id, url)
    }

    fn cached_photo(&self, url: &str) -> Option<Vec<u8>> {
        api::mcp_cached_photo(url)
    }
}

/// Theo dõi store để đóng/mở chốt quyền theo khoá app, đăng nhập và công tắc trong Cài đặt.
pub fn attach(store: &Entity<AppStore>, cx: &mut App) {
    let last = Rc::new(Cell::new(None));
    sync(store, &last, cx);
    cx.observe(store, move |store, cx| sync(&store, &last, cx))
        .detach();
}

fn start_server() -> std::io::Result<()> {
    server::start(server::socket_path(), Arc::new(LiveBackend), &GATE)
}

type SyncKey = (bool, bool, u64);

fn sync(store: &Entity<AppStore>, last: &Cell<Option<SyncKey>>, cx: &mut App) {
    let s = store.read(cx);
    let enabled = s.shell_settings.mcp_enabled;
    GATE.set(GateState::from_app(
        enabled,
        s.logged_in,
        s.app_lock.locked(),
    ));
    let key = (enabled, s.logged_in, s.session_gen);
    if last.replace(Some(key)) == Some(key) {
        return;
    }
    let lang = s.lang();
    if !enabled {
        server::stop();
        return;
    }
    if let Err(e) = start_server() {
        tracing::warn!("[mcp] không mở được socket: {e}");
        let store = store.clone();
        cx.defer(move |cx| {
            store.update(cx, |s, cx| {
                s.show_toast(
                    t(
                        lang,
                        "Không mở được kết nối cho trợ lý AI",
                        "Could not open the AI assistant connection",
                    ),
                    true,
                    cx,
                );
            });
        });
    }
    if key.1 {
        update_allowed(store, None, cx);
    }
}

/// Cho hoặc ngừng cho AI đọc một hội thoại.
pub fn set_chat_allowed(store: &Entity<AppStore>, tid: String, allow: bool, cx: &mut App) {
    update_allowed(store, Some((tid, allow)), cx);
}

/// Ghi thay đổi (nếu có) rồi nạp lại danh sách hội thoại được phép vào store.
fn update_allowed(store: &Entity<AppStore>, change: Option<(String, bool)>, cx: &mut App) {
    let sess = store.read(cx).session_gen;
    let api_gen = api::current_session_gen();
    let allowing = change.as_ref().map(|(_, allow)| *allow);
    store.update(cx, |_, cx| {
        cx.spawn(async move |this, cx| {
            let result = spawn_bg(async move {
                tokio::task::spawn_blocking(move || -> Result<HashSet<String>, String> {
                    if api::current_session_gen() != api_gen {
                        return Err("phiên đã đổi".into());
                    }
                    let db = api::mcp_db();
                    match change {
                        Some((tid, allow)) => access::set_chat_readable(db, &tid, allow),
                        None => access::load_readable_chats(db),
                    }
                })
                .await
                .map_err(|e| e.to_string())?
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update(cx, |s, cx| {
                if s.session_gen != sess {
                    return;
                }
                let lang = s.lang();
                match result {
                    Ok(ids) => {
                        s.mcp_chats = ids;
                        if let Some(allow) = allowing {
                            let msg = if allow {
                                t(
                                    lang,
                                    "Đã cho AI đọc hội thoại này",
                                    "AI can now read this chat",
                                )
                            } else {
                                t(
                                    lang,
                                    "Đã ngừng cho AI đọc hội thoại này",
                                    "AI can no longer read this chat",
                                )
                            };
                            s.show_toast(msg, false, cx);
                        }
                    }
                    Err(e) => {
                        tracing::warn!("[mcp] danh sách quyền: {e}");
                        s.show_toast(
                            t(
                                lang,
                                "Không lưu được quyền cho AI",
                                "Could not save AI access",
                            ),
                            true,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    });
}

/// Sao chép lệnh kết nối cho Claude Code. `renew` tạo mã mới và cắt quyền của mọi kết nối cũ.
pub fn copy_connect_command(store: &Entity<AppStore>, renew: bool, cx: &mut App) {
    let sess = store.read(cx).session_gen;
    store.update(cx, |_, cx| {
        cx.spawn(async move |this, cx| {
            let token = spawn_bg(async move {
                tokio::task::spawn_blocking(move || access::ensure_token(api::mcp_db(), renew))
                    .await
                    .map_err(|e| e.to_string())?
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update(cx, |s, cx| {
                if s.session_gen != sess {
                    return;
                }
                let lang = s.lang();
                if renew && token.is_ok() && s.shell_settings.mcp_enabled {
                    // Cắt hẳn các kết nối dùng mã cũ thay vì để chúng giữ chỗ.
                    server::stop();
                    if let Err(e) = start_server() {
                        tracing::warn!("[mcp] không mở lại được socket: {e}");
                    }
                }
                let command = token.and_then(|t| {
                    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                    Ok(connect_command(&exe.to_string_lossy(), &t, zalo_app::profile::active_profile_id()))
                });
                match command {
                    Ok(cmd) if crate::app::copy_to_clipboard(&cmd) => s.show_toast(
                        t(
                            lang,
                            "Đã sao chép. Dán vào Terminal để kết nối Claude Code",
                            "Copied. Paste into Terminal to connect Claude Code",
                        ),
                        false,
                        cx,
                    ),
                    Ok(_) => {
                        s.show_toast(t(lang, "Không sao chép được", "Could not copy"), true, cx)
                    }
                    Err(e) => {
                        tracing::warn!("[mcp] mã kết nối: {e}");
                        s.show_toast(
                            t(
                                lang,
                                "Không tạo được mã kết nối",
                                "Could not create a connection code",
                            ),
                            true,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    });
}

fn connect_command(exe: &str, token: &str, profile: &str) -> String {
    let exe = exe.replace('\'', r"'\''");
    let (name, pick) = if profile == zalo_app::profile::DEFAULT_PROFILE_ID {
        (String::new(), String::new())
    } else {
        (format!("-{profile}"), format!(" --profile {profile}"))
    };
    format!("claude mcp add zalux{name} -s user -e {TOKEN_ENV}={token} -- '{exe}' --mcp{pick}")
}

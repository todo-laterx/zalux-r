//! Test quyền và giao thức trên CSDL tạm, không đụng thư mục dữ liệu Zalo thật.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use zalo_app::db::Db;

use super::access::*;
use super::server::{self, serve_connection, HELLO};

mod insight;

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct FakeBackend {
    db: Db,
    epoch: AtomicU64,
    /// Tăng `epoch` ngay ở lần đọc kế tiếp để giả lập đổi tài khoản giữa chừng.
    switch_during_read: bool,
    saved: HashMap<String, String>,
    photos: HashMap<String, Vec<u8>>,
    dir: TestDir,
}

impl Backend for FakeBackend {
    fn epoch(&self) -> (u64, u64) {
        let step = u64::from(self.switch_during_read);
        (self.epoch.fetch_add(step, Ordering::SeqCst), 0)
    }
    fn db(&self) -> &Db {
        &self.db
    }
    fn saved_path(&self, chat_id: &str, url: &str) -> Option<String> {
        assert_eq!(chat_id, "open");
        self.saved.get(url).cloned()
    }
    fn cached_photo(&self, url: &str) -> Option<Vec<u8>> {
        self.photos.get(url).cloned()
    }
}

const FILE_URL: &str = "https://file.zdn.vn/hop-dong.pdf";
const OTHER_FILE_URL: &str = "https://file.zdn.vn/khac/hop-dong.pdf";
const PHOTO_URL: &str = "https://photo.zdn.vn/a.jpg";

fn add(db: &Db, tid: &str, id: &str, ts: i64, text: &str) {
    add_kind(db, tid, id, ts, text, "webchat", "");
}

fn add_kind(db: &Db, tid: &str, id: &str, ts: i64, text: &str, kind: &str, content: &str) {
    assert!(db.cache_message(tid, "them", "901", text, ts, Some(id), None, kind, content));
}

/// `open` được phép, `shut` chưa cấp quyền, `secret` đã cấp quyền nhưng đang ẩn.
fn backend() -> FakeBackend {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = TestDir(std::env::temp_dir().join(format!(
        "zalux-mcp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    )));
    std::fs::create_dir_all(&dir.0).unwrap();
    let db = Db::open(&dir.0).unwrap();
    for (id, name) in [("open", "Lan"), ("shut", "Bình"), ("secret", "Bí mật")] {
        db.remember_conversation(id, name, "", "user");
    }
    add(&db, "open", "101", 1_000, "Hẹn cà phê sáng mai");
    add(&db, "open", "102", 2_000, "Mang theo hợp đồng");
    add(&db, "shut", "201", 1_500, "Cà phê với Bình");
    add(&db, "secret", "301", 1_600, "Cà phê bí mật");
    db.sync_hidden_flags(&["secret".to_string()], None);
    assert!(db.is_conversation_hidden("secret").unwrap());
    set_chat_readable(&db, "open", true).unwrap();
    set_chat_readable(&db, "secret", true).unwrap();
    FakeBackend {
        db,
        epoch: AtomicU64::new(1),
        switch_during_read: false,
        saved: HashMap::new(),
        photos: HashMap::new(),
        dir,
    }
}

fn gate(state: GateState) -> &'static Gate {
    let gate: &'static Gate = Box::leak(Box::new(Gate::closed()));
    gate.set(state);
    gate
}

fn access(b: FakeBackend) -> (Access, Arc<FakeBackend>, &'static Gate) {
    let token = ensure_token(&b.db, false).unwrap();
    let gate = gate(GateState::Open);
    let b = Arc::new(b);
    (Access::new(b.clone(), gate, &token), b, gate)
}

#[test]
fn gate_is_closed_by_default_and_needs_every_condition() {
    assert_eq!(Gate::closed().state(), GateState::Off);
    assert_eq!(GateState::from_app(false, true, false), GateState::Off);
    assert_eq!(GateState::from_app(true, true, true), GateState::Locked);
    assert_eq!(
        GateState::from_app(true, false, false),
        GateState::LoggedOut
    );
    assert_eq!(GateState::from_app(true, true, false), GateState::Open);
}

#[test]
fn nothing_is_readable_until_a_chat_is_granted() {
    let b = backend();
    set_chat_readable(&b.db, "open", false).unwrap();
    set_chat_readable(&b.db, "secret", false).unwrap();
    let (a, _, _) = access(b);
    assert!(a.list_chats(false, "").unwrap().is_empty());
    assert!(a.search_messages("cà phê", None, 20).unwrap().is_empty());
    assert_eq!(
        a.read_messages("open", None, 10).unwrap_err(),
        Deny::ChatUnavailable
    );
}

#[test]
fn corrupt_or_unknown_access_levels_grant_nothing() {
    let b = backend();
    b.db.set_setting("mcp_access", "{broken");
    assert!(readable_chats(&b.db).is_empty());
    b.db.set_setting("mcp_access", r#"{"open":"send","shut":""}"#);
    assert!(readable_chats(&b.db).is_empty());
}

#[test]
fn hidden_ungranted_and_unknown_chats_look_the_same_in_every_tool() {
    let (a, _, _) = access(backend());
    let ids: Vec<String> = a
        .list_chats(false, "")
        .unwrap()
        .into_iter()
        .map(|c| c.chat_id)
        .collect();
    assert_eq!(ids, ["open"]);
    for (chat, msg) in [("secret", "301"), ("shut", "201"), ("nope", "1"), ("", "")] {
        assert_eq!(
            a.read_messages(chat, None, 10).unwrap_err(),
            Deny::ChatUnavailable
        );
        assert_eq!(
            a.message_file(chat, msg).unwrap_err(),
            Deny::ChatUnavailable
        );
        assert_eq!(
            a.search_messages("cà phê", Some(chat), 10).unwrap_err(),
            Deny::ChatUnavailable
        );
    }
    let hits = a.search_messages("ca phe", None, 20).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(
        (hits[0].chat_id.as_str(), hits[0].message_id.as_str()),
        ("open", "101")
    );
}

#[test]
fn hiding_or_revoking_a_chat_takes_effect_on_the_next_call() {
    let (a, b, _) = access(backend());
    assert_eq!(a.read_messages("open", None, 10).unwrap().messages.len(), 2);
    b.db.sync_hidden_flags(&["secret".into(), "open".into()], None);
    assert_eq!(
        a.read_messages("open", None, 10).unwrap_err(),
        Deny::ChatUnavailable
    );
    b.db.sync_hidden_flags(&["secret".into()], None);
    assert!(a.read_messages("open", None, 10).is_ok());
    set_chat_readable(&b.db, "open", false).unwrap();
    assert_eq!(
        a.read_messages("open", None, 10).unwrap_err(),
        Deny::ChatUnavailable
    );
}

#[test]
fn closed_gate_blocks_every_tool() {
    let (a, _, gate) = access(backend());
    for (state, deny) in [
        (GateState::Off, Deny::Off),
        (GateState::LoggedOut, Deny::LoggedOut),
        (GateState::Locked, Deny::Locked),
    ] {
        gate.set(state);
        assert_eq!(a.list_chats(false, "").unwrap_err(), deny);
        assert_eq!(a.read_messages("open", None, 10).unwrap_err(), deny);
        assert_eq!(a.search_messages("cà phê", None, 10).unwrap_err(), deny);
        assert_eq!(a.message_file("open", "101").unwrap_err(), deny);
    }
}

#[test]
fn renewing_the_code_cuts_off_open_connections() {
    let (a, b, _) = access(backend());
    let old = ensure_token(&b.db, false).unwrap();
    assert!(token_matches(&b.db, &old));
    let new = ensure_token(&b.db, true).unwrap();
    assert_ne!(old, new);
    assert!(!token_matches(&b.db, &old));
    assert!(!token_matches(&b.db, ""));
    assert_eq!(a.list_chats(false, "").unwrap_err(), Deny::TokenRevoked);
}

#[test]
fn account_switch_during_a_read_drops_the_result() {
    let mut b = backend();
    b.switch_during_read = true;
    let (a, _, _) = access(b);
    assert_eq!(
        a.read_messages("open", None, 10).unwrap_err(),
        Deny::AccountChanged
    );
}

#[test]
fn hidden_trashed_and_recalled_messages_do_not_leak() {
    let b = backend();
    add(&b.db, "open", "103", 3_000, "tin đã ẩn riêng");
    add(&b.db, "open", "104", 4_000, "tin trong thùng rác");
    add(&b.db, "open", "105", 5_000, "mật khẩu wifi là 12345");
    b.db.set_message_hidden("open", "103", "", 3_000, true)
        .unwrap();
    b.db.set_message_trashed("open", "104", "", 4_000, true)
        .unwrap();
    assert_eq!(b.db.recall_messages_by_ids(&["105".into()]), 1);
    let (a, _, _) = access(b);

    let page = a.read_messages("open", None, 50).unwrap();
    let ids: Vec<&str> = page
        .messages
        .iter()
        .map(|m| m.message_id.as_str())
        .collect();
    assert_eq!(ids, ["101", "102", "105"]);
    assert!(page.messages[2].recalled && page.messages[2].text.is_empty());

    let json = serde_json::to_string(&page).unwrap();
    for secret in ["ẩn riêng", "thùng rác", "wifi", "12345"] {
        assert!(!json.contains(secret), "{secret}");
    }
    for query in ["ẩn riêng", "thùng rác", "wifi"] {
        assert!(
            a.search_messages(query, None, 20).unwrap().is_empty(),
            "{query}"
        );
    }
    for id in ["103", "104", "105"] {
        assert_eq!(
            a.message_file("open", id).unwrap_err(),
            Deny::MessageUnavailable
        );
    }
}

#[test]
fn quotes_only_expose_the_quoted_message_id() {
    let b = backend();
    let content = json!({
        "title": "ok nhé",
        "quote": { "ownerId": "901", "msg": "câu gốc đã thu hồi", "globalMsgId": 101, "ts": 1_000 }
    });
    add_kind(
        &b.db,
        "open",
        "106",
        6_000,
        "ok nhé",
        "webchat",
        &content.to_string(),
    );
    let (a, _, _) = access(b);
    let json = serde_json::to_string(&a.read_messages("open", None, 1).unwrap()).unwrap();
    assert!(json.contains("ok nhé"));
    assert!(!json.contains("câu gốc"));
}

#[test]
fn loading_the_list_revokes_hidden_chats_for_good() {
    let b = backend();
    assert_eq!(
        load_readable_chats(&b.db).unwrap(),
        ["open".to_string()].into()
    );
    b.db.sync_hidden_flags(&[], None);
    assert!(!b.db.is_conversation_hidden("secret").unwrap());
    let (a, _, _) = access(b);
    assert_eq!(
        a.read_messages("secret", None, 10).unwrap_err(),
        Deny::ChatUnavailable
    );
}

#[test]
fn raw_json_and_cdn_links_are_stripped_but_typed_links_stay() {
    let b = backend();
    let cdn = "https://photo.zdn.vn/x.jpg?key=abc";
    add_kind(&b.db, "open", "130", 9_300, cdn, "chat.photo", cdn);
    add_kind(
        &b.db,
        "open",
        "131",
        9_400,
        r#"{"phone":"09","qrCodeUrl":"https://qr"}"#,
        "chat.recommended",
        "",
    );
    add(&b.db, "open", "132", 9_500, "https://example.com/bai-viet");
    add(&b.db, "open", "133", 9_600, r#"{"cau_hinh":"example"}"#);
    let (a, _, _) = access(b);
    let read = serde_json::to_string(&a.read_messages("open", None, 50).unwrap()).unwrap();
    let mut found = String::new();
    for q in ["photo", "qrCodeUrl", "example"] {
        found += &serde_json::to_string(&a.search_messages(q, None, 20).unwrap()).unwrap();
    }
    for out in [read, found] {
        assert!(
            !out.contains("zdn.vn") && !out.contains("qrCodeUrl"),
            "{out}"
        );
        assert!(out.contains("https://example.com/bai-viet"));
        assert!(
            out.contains("cau_hinh"),
            "JSON người dùng tự gõ phải còn nguyên: {out}"
        );
    }
}

#[test]
fn paging_backwards_returns_every_message_once() {
    let b = backend();
    // Ba tin cùng mốc thời gian (album) nằm ngay ranh giới trang.
    for id in ["110", "111", "112"] {
        add(&b.db, "open", id, 7_000, &format!("ảnh {id}"));
    }
    add(&b.db, "open", "113", 8_000, "cuối");
    let (a, _, _) = access(b);
    let (mut before, mut seen) = (None, Vec::new());
    loop {
        let page = a.read_messages("open", before, 2).unwrap();
        seen.extend(page.messages.into_iter().map(|m| m.message_id));
        match page.next_before_ms {
            Some(ts) => before = Some(ts),
            None => break,
        }
        assert!(seen.len() < 20, "phân trang không dừng");
    }
    seen.sort();
    assert_eq!(seen, ["101", "102", "110", "111", "112", "113"]);
}

#[test]
fn ai_search_does_not_cancel_or_get_cancelled_by_the_search_box() {
    let (a, b, _) = access(backend());
    std::thread::scope(|s| {
        // Người dùng gõ liên tục trong ô tìm kiếm.
        s.spawn(|| {
            for _ in 0..2_000 {
                let _ = b.db.search_messages(None, "hợp", 10);
            }
        });
        for _ in 0..100 {
            assert_eq!(a.search_messages("cà phê", None, 10).unwrap().len(), 1);
        }
    });
}

#[test]
fn search_rejects_empty_and_oversized_queries() {
    let (a, _, _) = access(backend());
    assert_eq!(
        a.search_messages("  ", None, 10).unwrap_err(),
        Deny::BadQuery
    );
    assert_eq!(
        a.search_messages(&"a".repeat(201), None, 10).unwrap_err(),
        Deny::BadQuery
    );
}

#[test]
fn files_resolve_only_by_exact_url_and_only_when_already_local() {
    let mut b = backend();
    let mine = b.dir.0.join("hop-dong.pdf");
    std::fs::write(&mine, b"%PDF").unwrap();
    let mine = mine.to_string_lossy().to_string();
    for (id, ts, url) in [("120", 9_000, FILE_URL), ("121", 9_100, OTHER_FILE_URL)] {
        let content = json!({ "title": "hop-dong.pdf", "href": url, "params": {"fileSize": "4"} });
        add_kind(
            &b.db,
            "open",
            id,
            ts,
            "[Tệp]",
            "share.file",
            &content.to_string(),
        );
    }
    add_kind(
        &b.db,
        "open",
        "122",
        9_200,
        "[Ảnh]",
        "chat.photo",
        &json!({ "href": PHOTO_URL, "thumb": PHOTO_URL }).to_string(),
    );
    b.saved.insert(FILE_URL.into(), mine.clone());
    b.photos
        .insert(PHOTO_URL.into(), b"\xFF\xD8\xFF\xE0jpeg".to_vec());
    let (a, _, _) = access(b);

    let file = a.message_file("open", "120").unwrap();
    assert_eq!(file.local_path.as_deref(), Some(mine.as_str()));
    // Cùng tên nhưng khác URL: không được trả nhầm tệp kia.
    let other = a.message_file("open", "121").unwrap();
    assert!(other.local_path.is_none() && other.image.is_none());
    assert!(!serde_json::to_string(&other).unwrap().contains("zdn.vn"));
    assert_eq!(
        a.message_file("open", "122").unwrap().image.unwrap().mime,
        "image/jpeg"
    );
    assert_eq!(a.message_file("open", "101").unwrap_err(), Deny::NoFile);
    assert_eq!(
        a.message_file("open", "201").unwrap_err(),
        Deny::MessageUnavailable
    );
}

#[test]
fn file_of_a_message_without_server_id_is_found_by_client_id() {
    let b = backend();
    let content = json!({ "title": "moi.pdf", "href": FILE_URL }).to_string();
    assert!(b.db.cache_message(
        "open",
        "me",
        "me",
        "[Tệp]",
        9_900,
        None,
        Some("c-77"),
        "share.file",
        &content
    ));
    let (a, _, _) = access(b);
    let last = a.read_messages("open", None, 1).unwrap().messages.remove(0);
    assert_eq!(last.message_id, "c-77");
    assert_eq!(
        a.message_file("open", "c-77").unwrap().attachment.name,
        "moi.pdf"
    );
    assert_eq!(
        a.message_file("open", "").unwrap_err(),
        Deny::MessageUnavailable
    );
}

// --- Giao thức ---

struct Client {
    read: BufReader<tokio::io::ReadHalf<DuplexStream>>,
    write: tokio::io::WriteHalf<DuplexStream>,
}

impl Client {
    fn connect(b: Arc<FakeBackend>, gate: &'static Gate) -> Self {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (r, w) = tokio::io::split(theirs);
        drop(tokio::spawn(serve_connection(r, w, b, gate)));
        let (read, write) = tokio::io::split(ours);
        Self {
            read: BufReader::new(read),
            write,
        }
    }

    async fn send(&mut self, line: &str) {
        self.write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn line(&mut self) -> String {
        let mut s = String::new();
        self.read.read_line(&mut s).await.unwrap();
        s
    }

    async fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        )
        .await;
        let v: Value = serde_json::from_str(&self.line().await).unwrap();
        assert_eq!(v["id"], id, "{v}");
        v["result"].clone()
    }
}

#[tokio::test]
async fn wrong_or_missing_token_is_rejected_before_any_mcp_message() {
    let (_, b, gate) = access(backend());
    for hello in [
        format!("{HELLO}{}", "0".repeat(64)),
        HELLO.trim_end().to_string(),
        "GET / HTTP/1.1".into(),
    ] {
        let mut c = Client::connect(b.clone(), gate);
        c.send(&hello).await;
        let mut rest = String::new();
        c.read.read_to_string(&mut rest).await.unwrap();
        assert!(!rest.starts_with("OK"), "{hello}: {rest}");
    }
}

#[tokio::test]
async fn real_client_flow_exposes_only_read_tools_and_obeys_the_lock() {
    let (_, b, gate) = access(backend());
    let token = ensure_token(&b.db, false).unwrap();
    let mut c = Client::connect(b, gate);
    c.send(&format!("{HELLO}{token}")).await;
    assert_eq!(c.line().await, "OK\n");

    let init = c
        .call(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }),
        )
        .await;
    assert_eq!(init["serverInfo"]["name"], "zalux");
    c.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await;

    let tools = c.call(2, "tools/list", json!({})).await;
    let mut names: Vec<&str> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            assert_eq!(t["annotations"]["readOnlyHint"], true);
            t["name"].as_str().unwrap()
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "find_messages",
            "get_message_file",
            "list_chats",
            "message_stats",
            "new_messages",
            "read_messages",
            "search_messages"
        ]
    );

    let read = json!({"name": "read_messages", "arguments": {"chat_id": "open"}});
    let out = c.call(3, "tools/call", read.clone()).await;
    let page: Value = serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(page["messages"][0]["text"], "Hẹn cà phê sáng mai");

    let hidden = json!({"name": "read_messages", "arguments": {"chat_id": "secret"}});
    assert_eq!(c.call(4, "tools/call", hidden).await["isError"], true);

    gate.set(GateState::Locked);
    let locked = c.call(5, "tools/call", read).await;
    assert_eq!(locked["isError"], true);
    assert!(!locked.to_string().contains("cà phê"));
}

/// Phiên bản giao thức mới bỏ bước `initialize`: mỗi yêu cầu tự mang thông tin trong `_meta`.
#[tokio::test]
async fn newer_protocol_without_initialize_is_served_and_gated_too() {
    let (_, b, gate) = access(backend());
    let token = ensure_token(&b.db, false).unwrap();
    let mut c = Client::connect(b, gate);
    c.send(&format!("{HELLO}{token}")).await;
    assert_eq!(c.line().await, "OK\n");
    let with_meta = |mut params: Value| {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        params
    };
    let found = c.call(1, "server/discover", with_meta(json!({}))).await;
    assert!(found["capabilities"]["tools"].is_object(), "{found}");
    let tools = c.call(2, "tools/list", with_meta(json!({}))).await;
    assert_eq!(tools["tools"].as_array().unwrap().len(), 7);
    let call =
        |chat: &str| with_meta(json!({"name": "read_messages", "arguments": {"chat_id": chat}}));
    let open = c.call(3, "tools/call", call("open")).await;
    assert!(open.to_string().contains("Hẹn cà phê"), "{open}");
    assert_eq!(
        c.call(4, "tools/call", call("secret")).await["isError"],
        true
    );
}

#[test]
fn socket_is_private_and_goes_away_when_ai_access_is_turned_off() {
    use std::io::Read as _;
    use std::os::unix::fs::PermissionsExt as _;

    let (_, b, gate) = access(backend());
    let token = ensure_token(&b.db, false).unwrap();
    let path = b.dir.0.join("m.sock");
    // Socket mồ côi của lần chạy trước không được chặn lần bật này.
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    server::start(path.clone(), b.clone(), gate).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    assert!(super::shim::connect(&path, &"0".repeat(64)).is_err());
    let mut live = super::shim::connect(&path, &token).unwrap();
    // Hết chỗ thì báo đúng lý do, không báo nhầm là sai mã.
    let mut more = Vec::new();
    let full = loop {
        match super::shim::connect(&path, &token) {
            Ok(s) => more.push(s),
            Err(e) => break e,
        }
        assert!(more.len() < 20, "không giới hạn số kết nối");
    };
    assert!(full.contains("quá nhiều"), "{full}");
    live.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();

    server::stop();
    assert!(!path.exists());
    assert!(super::shim::connect(&path, &token).is_err());
    assert_eq!(
        live.read(&mut [0u8; 8]).unwrap(),
        0,
        "kết nối đang mở phải bị cắt"
    );
}

#[test]
fn every_profile_has_its_own_socket_and_command() {
    assert_eq!(server::socket_name("default"), "zalux-mcp.sock");
    assert_eq!(server::socket_name("profile-2"), "zalux-mcp-profile-2.sock");
    assert_eq!(
        super::connect_command("/z", "abc", "profile-2"),
        "claude mcp add zalux-profile-2 -s user -e ZALUX_MCP_TOKEN=abc -- '/z' --mcp --profile profile-2"
    );
}

#[test]
fn connect_command_quotes_the_app_path() {
    let cmd = super::connect_command("/Applications/It's Zalux.app/zalux-r", "abc", "default");
    assert_eq!(
        cmd,
        r"claude mcp add zalux -s user -e ZALUX_MCP_TOKEN=abc -- '/Applications/It'\''s Zalux.app/zalux-r' --mcp"
    );
}

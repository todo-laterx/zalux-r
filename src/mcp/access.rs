//! Chốt quyền và phần đọc dữ liệu của cầu MCP. Mọi công cụ đều đi qua [`Access::guarded`] và
//! [`Access::authorize`]; chỗ nào không chắc chắn thì từ chối.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use zalo_app::db::{ConversationRow, Db};
use zalo_app::vault;

use super::insight::{name_matches, with_quotes};
use crate::api::{looks_like_raw_json, message_from_row, Attachment, Message};
use crate::ui::common::copy_stamp;

const TOKEN_KEY: &str = "mcp_token";
const ACL_KEY: &str = "mcp_access";
const LEVEL_READ: &str = "read";

const HISTORY_SCAN: u32 = 200;
pub const READ_MAX: usize = 100;
pub const SEARCH_MAX: usize = 50;
const QUERY_MAX_CHARS: usize = 200;
const TEXT_MAX_CHARS: usize = 4_000;
const IMAGE_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Trạng thái app nhìn từ phía cầu MCP. Mặc định là đóng cho tới khi giao diện báo đã mở khoá.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum GateState {
    Off = 0,
    LoggedOut = 1,
    Locked = 2,
    Open = 3,
}

impl GateState {
    pub fn from_app(enabled: bool, logged_in: bool, locked: bool) -> Self {
        match (enabled, logged_in, locked) {
            (false, _, _) => Self::Off,
            (true, _, true) => Self::Locked,
            (true, false, false) => Self::LoggedOut,
            (true, true, false) => Self::Open,
        }
    }
}

pub struct Gate(AtomicU8);

impl Gate {
    pub const fn closed() -> Self {
        Self(AtomicU8::new(GateState::Off as u8))
    }

    pub fn set(&self, state: GateState) {
        self.0.store(state as u8, Ordering::SeqCst);
    }

    pub fn state(&self) -> GateState {
        match self.0.load(Ordering::SeqCst) {
            1 => GateState::LoggedOut,
            2 => GateState::Locked,
            3 => GateState::Open,
            _ => GateState::Off,
        }
    }
}

/// Lý do từ chối, viết cho AI đọc. Hội thoại ẩn, chưa cấp quyền và không tồn tại dùng chung một câu
/// để AI không dò ra được hội thoại ẩn (`[CRIT-05]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deny {
    Off,
    LoggedOut,
    Locked,
    TokenRevoked,
    ChatUnavailable,
    MessageUnavailable,
    NoFile,
    BadQuery,
    BadRange,
    AccountChanged,
    Storage,
}

impl Deny {
    pub fn message(self) -> &'static str {
        match self {
            Self::Off => "AI access is turned off in Zalux.",
            Self::LoggedOut => "Zalux is not logged in.",
            Self::Locked => "Zalux is locked. Ask the user to unlock it, then try again.",
            Self::TokenRevoked => {
                "This connection code is no longer valid. Ask the user to copy a new connect command from Zalux settings."
            }
            Self::ChatUnavailable => {
                "This chat is not available. The user has to allow it in Zalux first. Use list_chats to see allowed chats."
            }
            Self::MessageUnavailable => "This message is not available in this chat.",
            Self::NoFile => "This message has no file or image.",
            Self::BadQuery => "The search text must be 1 to 200 characters.",
            Self::BadRange => {
                "since and until must look like 2026-01-31 or 2026-01-31 08:00, in the local time of this computer, with since before until."
            }
            Self::AccountChanged => "The Zalo account changed while reading. Try again.",
            Self::Storage => "Zalux could not read its local data.",
        }
    }
}

/// Nguồn dữ liệu: bản thật đọc qua `crate::api`, bản test dùng CSDL tạm.
pub trait Backend: Send + Sync + 'static {
    /// Đổi giá trị mỗi khi đăng nhập, đăng xuất hoặc chuyển tài khoản.
    fn epoch(&self) -> (u64, u64);
    fn db(&self) -> &Db;
    fn saved_path(&self, chat_id: &str, url: &str) -> Option<String>;
    fn cached_photo(&self, url: &str) -> Option<Vec<u8>>;
}

// --- Mã kết nối và danh sách quyền, lưu trong CSDL mã hoá của từng tài khoản ---

/// Ghi rồi đọc lại, vì `Db::set_setting` nuốt lỗi còn việc gỡ quyền thì không được hỏng âm thầm.
fn put_setting(db: &Db, key: &str, value: &str) -> Result<(), String> {
    db.set_setting(key, value);
    if db.setting(key).as_deref() == Some(value) {
        Ok(())
    } else {
        Err(format!("không ghi được {key}"))
    }
}

fn stored_token(db: &Db) -> Option<String> {
    db.setting(TOKEN_KEY).filter(|t| t.len() == 64)
}

pub fn token_matches(db: &Db, presented: &str) -> bool {
    stored_token(db).is_some_and(|t| vault::ct_eq(t.as_bytes(), presented.as_bytes()))
}

/// Mã kết nối hiện tại; tạo mới nếu chưa có hoặc khi `renew` (mọi kết nối cũ mất hiệu lực ngay).
pub fn ensure_token(db: &Db, renew: bool) -> Result<String, String> {
    if let Some(token) = stored_token(db).filter(|_| !renew) {
        return Ok(token);
    }
    let token = vault::encode_hex(&vault::random_bytes::<32>()?);
    put_setting(db, TOKEN_KEY, &token)?;
    Ok(token)
}

fn access_map(db: &Db) -> BTreeMap<String, String> {
    db.setting(ACL_KEY)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Các hội thoại đang được cấp quyền đọc. Mức quyền lạ bị coi như không có quyền.
pub fn readable_chats(db: &Db) -> HashSet<String> {
    access_map(db)
        .into_iter()
        .filter(|(_, level)| level == LEVEL_READ)
        .map(|(id, _)| id)
        .collect()
}

pub fn set_chat_readable(db: &Db, id: &str, allow: bool) -> Result<HashSet<String>, String> {
    let id = id.trim();
    edit_access(db, |map| {
        if allow && !id.is_empty() {
            map.insert(id.to_string(), LEVEL_READ.to_string());
        } else {
            map.remove(id);
        }
    })
}

/// Nạp danh sách quyền và gỡ hẳn hội thoại đang ẩn, để sau này bỏ ẩn thì phải cấp quyền lại.
pub fn load_readable_chats(db: &Db) -> Result<HashSet<String>, String> {
    edit_access(db, |map| {
        map.retain(|id, _| db.is_conversation_hidden(id) != Ok(true))
    })
}

fn edit_access(
    db: &Db,
    edit: impl FnOnce(&mut BTreeMap<String, String>),
) -> Result<HashSet<String>, String> {
    static WRITE: Mutex<()> = Mutex::new(());
    let _guard = WRITE.lock().map_err(|e| e.to_string())?;
    let old = access_map(db);
    let mut map = old.clone();
    edit(&mut map);
    if map != old {
        let json = serde_json::to_string(&map).map_err(|e| e.to_string())?;
        put_setting(db, ACL_KEY, &json)?;
    }
    Ok(readable_chats(db))
}

/// Các hội thoại AI được đọc ngay lúc này: đã cấp quyền, còn tồn tại và không ẩn.
pub(super) fn allowed_chats(db: &Db) -> Vec<ConversationRow> {
    let granted = readable_chats(db);
    if granted.is_empty() {
        return Vec::new();
    }
    db.conversations()
        .into_iter()
        .filter(|c| granted.contains(&c.id) && !c.hidden)
        .collect()
}

// --- Dữ liệu trả cho AI. Không bao giờ chứa `raw`/`content` vì ở đó còn bản gốc của tin thu hồi ---

#[derive(Debug, PartialEq, Serialize)]
pub struct ChatOut {
    pub chat_id: String,
    pub name: String,
    pub kind: String,
    pub unread: i64,
    pub last_message_at: String,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct AttachmentOut {
    pub kind: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// Chỉ có với liên kết người dùng chia sẻ, không đưa URL tệp trên máy chủ Zalo.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub link: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<i64>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct MessageOut {
    pub message_id: String,
    pub time: String,
    pub timestamp_ms: i64,
    pub from_me: bool,
    pub sender: String,
    /// Dùng lại được ở bộ lọc `sender`; trống khi là tin của chính người dùng.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sender_id: String,
    pub text: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub recalled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<AttachmentOut>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reply_to_message_id: String,
    /// Chỉ có khi tin được trả lời vẫn còn xem được trên máy này.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<QuoteOut>,
    /// Tên những người được nhắc (`me` là người dùng, `everyone` là @All).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct QuoteOut {
    pub sender: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Loại đính kèm của câu gốc (`image`, `file`, `voice`...).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub attachment: String,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct PageOut {
    pub chat_id: String,
    pub messages: Vec<MessageOut>,
    /// Truyền lại vào `before_ms` để đọc tiếp tin cũ hơn; `null` là đã hết.
    pub next_before_ms: Option<i64>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct HitOut {
    pub chat_id: String,
    pub chat_name: String,
    pub message_id: String,
    pub time: String,
    pub timestamp_ms: i64,
    pub from_me: bool,
    pub sender: String,
    pub text: String,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct FileOut {
    pub attachment: AttachmentOut,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    pub note: &'static str,
    #[serde(skip)]
    pub image: Option<ImageOut>,
}

#[derive(Debug, PartialEq)]
pub struct ImageOut {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
}

// --- Đọc có kiểm quyền ---

#[derive(Clone)]
pub struct Access {
    backend: Arc<dyn Backend>,
    gate: &'static Gate,
    token: Arc<str>,
}

impl Access {
    pub fn new(backend: Arc<dyn Backend>, gate: &'static Gate, token: &str) -> Self {
        Self {
            backend,
            gate,
            token: token.into(),
        }
    }

    fn check_open(&self) -> Result<(), Deny> {
        match self.gate.state() {
            GateState::Open => {}
            GateState::Off => return Err(Deny::Off),
            GateState::LoggedOut => return Err(Deny::LoggedOut),
            GateState::Locked => return Err(Deny::Locked),
        }
        if token_matches(self.backend.db(), &self.token) {
            Ok(())
        } else {
            Err(Deny::TokenRevoked)
        }
    }

    /// Kiểm tra trước và sau khi đọc: app bị khoá, tắt quyền hay đổi tài khoản giữa chừng thì bỏ
    /// kết quả đã đọc.
    pub(super) fn guarded<T>(&self, read: impl FnOnce(&Db) -> Result<T, Deny>) -> Result<T, Deny> {
        let epoch = self.backend.epoch();
        self.check_open()?;
        let out = read(self.backend.db());
        if self.backend.epoch() != epoch {
            return Err(Deny::AccountChanged);
        }
        self.check_open()?;
        out
    }

    /// Đổi khi người dùng tạo mã kết nối mới hoặc xoá sạch dữ liệu tài khoản.
    pub(super) fn token(&self) -> &str {
        &self.token
    }

    pub(super) fn authorize(db: &Db, chat_id: &str) -> Result<ConversationRow, Deny> {
        let row = allowed_chats(db)
            .into_iter()
            .find(|c| c.id == chat_id.trim())
            .ok_or(Deny::ChatUnavailable)?;
        match db.is_conversation_hidden(&row.id) {
            Ok(false) => Ok(row),
            Ok(true) => Err(Deny::ChatUnavailable),
            Err(_) => Err(Deny::Storage),
        }
    }

    /// Đọc trong một hội thoại, xác nhận lại quyền sau khi đọc xong.
    fn in_chat<T>(
        &self,
        chat_id: &str,
        read: impl FnOnce(&Db, &ConversationRow) -> Result<T, Deny>,
    ) -> Result<T, Deny> {
        self.guarded(|db| {
            let chat = Self::authorize(db, chat_id)?;
            let out = read(db, &chat)?;
            Self::authorize(db, &chat.id)?;
            Ok(out)
        })
    }

    /// `name`: chỉ lấy hội thoại có tên chứa chữ này, gõ không dấu cũng được.
    pub fn list_chats(&self, unread_only: bool, name: &str) -> Result<Vec<ChatOut>, Deny> {
        self.guarded(|db| {
            let names = Names::load(db);
            Ok(allowed_chats(db)
                .into_iter()
                .filter(|c| !unread_only || c.unread > 0)
                .filter(|c| name_matches(&names.chat(c), name) || name_matches(&c.name, name))
                .map(|c| ChatOut {
                    name: names.chat(&c),
                    kind: match c.conv_type.as_str() {
                        "group" | "oa" | "cloud" => c.conv_type.clone(),
                        _ => "person".into(),
                    },
                    unread: c.unread.max(0),
                    last_message_at: copy_stamp(c.last_ts),
                    chat_id: c.id,
                })
                .collect())
        })
    }

    pub fn read_messages(
        &self,
        chat_id: &str,
        before_ms: Option<i64>,
        limit: usize,
    ) -> Result<PageOut, Deny> {
        let limit = limit.clamp(1, READ_MAX);
        self.in_chat(chat_id, |db, chat| {
            let rows = db
                .history(&chat.id, before_ms, None, HISTORY_SCAN)
                .map_err(|_| Deny::Storage)?;
            let oldest_scanned = rows.iter().filter_map(|r| r["ts"].as_i64()).min();
            let visible: Vec<Message> = rows
                .iter()
                .map(message_from_row)
                .filter(|m| !m.hidden)
                .collect();
            // Không cắt giữa các tin cùng mốc thời gian (album), nếu không trang sau sẽ bỏ sót.
            let mut start = visible.len().saturating_sub(limit);
            while start > 0 && visible[start - 1].ts == visible[start].ts {
                start -= 1;
            }
            let next_before_ms = if start > 0 {
                Some(visible[start].ts)
            } else {
                oldest_scanned
            };
            let names = Names::load(db);
            Ok(PageOut {
                chat_id: chat.id.clone(),
                messages: with_quotes(db, &names, chat, &visible[start..]),
                next_before_ms,
            })
        })
    }

    pub fn search_messages(
        &self,
        query: &str,
        chat_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HitOut>, Deny> {
        let query = query.trim();
        if query.is_empty() || query.chars().count() > QUERY_MAX_CHARS {
            return Err(Deny::BadQuery);
        }
        let limit = limit.clamp(1, SEARCH_MAX);
        self.guarded(|db| {
            let chats = match chat_id {
                Some(id) => vec![Self::authorize(db, id)?],
                None => allowed_chats(db),
            };
            let names = Names::load(db);
            let mut hits = Vec::new();
            for chat in &chats {
                let rows = db
                    .search_thread_detached(&chat.id, query, limit)
                    .map_err(|_| Deny::Storage)?;
                hits.extend(
                    rows.iter()
                        .map(message_from_row)
                        .filter(|m| !m.hidden && !is_recalled(m))
                        .map(|m| names.hit(chat, &m)),
                );
            }
            let still_allowed: HashSet<String> =
                allowed_chats(db).into_iter().map(|c| c.id).collect();
            hits.retain(|h| still_allowed.contains(&h.chat_id));
            hits.sort_by_key(|h| std::cmp::Reverse(h.timestamp_ms));
            hits.truncate(limit);
            Ok(hits)
        })
    }

    /// Tệp hoặc ảnh của một tin, chỉ khi đã có sẵn trên máy. Không tải gì từ mạng.
    pub fn message_file(&self, chat_id: &str, message_id: &str) -> Result<FileOut, Deny> {
        self.in_chat(chat_id, |db, chat| {
            let msg = Self::visible_message(db, &chat.id, message_id.trim())?;
            let att = msg
                .attachment
                .as_ref()
                .filter(|a| is_file_kind(&a.kind))
                .ok_or(Deny::NoFile)?;
            Ok(self.local_file(&chat.id, att))
        })
    }

    fn visible_message(db: &Db, chat_id: &str, message_id: &str) -> Result<Message, Deny> {
        if message_id.is_empty() {
            return Err(Deny::MessageUnavailable);
        }
        // Tin vừa gửi có thể chỉ có `cliMsgId`, khi đó tìm trong các tin mới nhất.
        let before = db
            .msg_ts_by_id(chat_id, message_id)
            .map(|ts| ts.saturating_add(1));
        // Đi qua `history` để dùng đúng bộ lọc tin đã xoá và đã vào Thùng rác.
        db.history(chat_id, before, None, HISTORY_SCAN)
            .map_err(|_| Deny::Storage)?
            .iter()
            .map(message_from_row)
            .find(|m| m.id == message_id && !m.hidden && !is_recalled(m))
            .ok_or(Deny::MessageUnavailable)
    }

    fn local_file(&self, chat_id: &str, att: &Attachment) -> FileOut {
        let urls = [&att.href, &att.url, &att.thumb];
        let urls = || urls.into_iter().filter(|u| !u.trim().is_empty());
        let local_path = urls()
            .take(if att.kind == "image" { 3 } else { 1 })
            .find_map(|u| self.backend.saved_path(chat_id, u))
            .filter(|p| std::path::Path::new(p).exists());
        let image = (local_path.is_none() && att.kind == "image")
            .then(|| urls().find_map(|u| self.backend.cached_photo(u)))
            .flatten()
            .and_then(image_out);
        let note = match (&local_path, &image) {
            (Some(_), _) => "The file is on this computer at local_path.",
            (None, Some(_)) => "The image is attached.",
            (None, None) => {
                "Not saved on this computer yet. Ask the user to open or download it in Zalux first."
            }
        };
        FileOut {
            attachment: attachment_out(att),
            local_path,
            note,
            image,
        }
    }
}

fn image_out(bytes: Vec<u8>) -> Option<ImageOut> {
    if bytes.len() > IMAGE_MAX_BYTES {
        return None;
    }
    let mime = match image::guess_format(&bytes).ok()? {
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::WebP => "image/webp",
        image::ImageFormat::Gif => "image/gif",
        _ => return None,
    };
    Some(ImageOut { bytes, mime })
}

fn is_recalled(m: &Message) -> bool {
    matches!(m.kind.as_str(), "chat.undo" | "recall")
}

fn is_file_kind(kind: &str) -> bool {
    matches!(kind, "image" | "gif" | "video" | "file" | "voice")
}

fn clip(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(TEXT_MAX_CHARS) {
        Some((end, _)) => format!("{} [cut]", &text[..end]),
        None => text.to_string(),
    }
}

/// Bỏ JSON thô và URL trần (đường dẫn CDN của Zalo có thể kèm khoá truy cập).
fn clean(text: &str, allow_url: bool) -> String {
    let bare_url = text.trim().starts_with("http") && !text.trim().contains(char::is_whitespace);
    if looks_like_raw_json(text) || (bare_url && !allow_url) {
        String::new()
    } else {
        clip(text)
    }
}

fn message_text(m: &Message) -> String {
    // Chữ người dùng tự gõ thì giữ nguyên, kể cả khi họ dán JSON hay liên kết.
    if matches!(m.kind.as_str(), "" | "webchat") {
        return clip(&m.text);
    }
    let media =
        is_media_kind(&m.kind) || m.attachment.as_ref().is_some_and(|a| is_file_kind(&a.kind));
    clean(&m.text, !media)
}

/// Kết quả tìm kiếm không có `content` nên phải nhận ra tin tệp/ảnh theo loại tin.
fn is_media_kind(kind: &str) -> bool {
    [
        "chat.photo",
        "chat.doodle",
        "chat.gif",
        "chat.video",
        "chat.voice",
        "chat.file",
        "share.file",
    ]
    .iter()
    .any(|k| kind.starts_with(k))
}

fn attachment_out(a: &Attachment) -> AttachmentOut {
    let is_link = a.kind == "link";
    AttachmentOut {
        kind: a.kind.clone(),
        name: clean(&a.title, is_link),
        detail: if a.detail == a.title {
            String::new()
        } else {
            clean(&a.detail, is_link)
        },
        link: if is_link {
            a.url.clone()
        } else {
            String::new()
        },
        // Với tin thoại và cuộc gọi, `size` là thời lượng chứ không phải dung lượng.
        size_bytes: (a.kind == "file" && a.size > 0).then_some(a.size),
    }
}

/// Bảng tên để đổi id người gửi và id hội thoại thành tên hiển thị.
pub(super) struct Names {
    users: HashMap<String, String>,
    aliases: HashMap<String, String>,
    me: String,
}

impl Names {
    pub(super) fn load(db: &Db) -> Self {
        Self {
            users: db.user_names(),
            aliases: db
                .setting("user_aliases")
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default(),
            me: db.current_owner_uid().unwrap_or_default(),
        }
    }

    /// Tên của một người gửi trong hội thoại; CSDL cũ có chỗ ghi thẳng tên thay cho id.
    pub(super) fn person(&self, chat: &ConversationRow, id: &str) -> String {
        if id == chat.id {
            return self.chat(chat);
        }
        self.user(id).unwrap_or_else(|| id.to_string())
    }

    fn mention(&self, uid: &str) -> String {
        match uid {
            "-1" => "everyone".into(),
            _ if uid == self.me => "me".into(),
            _ => self.user(uid).unwrap_or_else(|| uid.to_string()),
        }
    }

    fn user(&self, id: &str) -> Option<String> {
        [self.aliases.get(id), self.users.get(id)]
            .into_iter()
            .flatten()
            .map(|n| n.trim())
            .find(|n| !n.is_empty())
            .map(str::to_string)
    }

    pub(super) fn chat(&self, c: &ConversationRow) -> String {
        let own = c.name.trim();
        let alias = (c.conv_type != "group")
            .then(|| self.aliases.get(&c.id))
            .flatten()
            .map(|a| a.trim())
            .filter(|a| !a.is_empty());
        match alias {
            Some(a) => a.to_string(),
            None if !own.is_empty() => own.to_string(),
            None => self.user(&c.id).unwrap_or_else(|| c.id.clone()),
        }
    }

    fn sender(&self, m: &Message) -> String {
        if m.mine {
            return "me".into();
        }
        self.user(&m.sender_uid)
            .or_else(|| self.user(&m.sender))
            .unwrap_or_else(|| m.sender.clone())
    }

    pub(super) fn message(&self, m: &Message) -> MessageOut {
        let recalled = is_recalled(m);
        MessageOut {
            message_id: m.id.clone(),
            time: copy_stamp(m.ts),
            timestamp_ms: m.ts,
            from_me: m.mine,
            sender: self.sender(m),
            sender_id: if m.mine { String::new() } else { m.sender_uid.clone() },
            text: if recalled {
                String::new()
            } else {
                message_text(m)
            },
            recalled,
            attachment: m
                .attachment
                .as_ref()
                .filter(|_| !recalled)
                .map(attachment_out),
            // Chỉ đưa id: câu trích có thể là chữ của tin đã thu hồi hoặc đã ẩn.
            reply_to_message_id: m
                .quote
                .as_ref()
                .filter(|_| !recalled)
                .map(|q| q.msg_id.clone())
                .unwrap_or_default(),
            reply_to: None,
            mentions: m.mentions.iter().filter(|_| !recalled).map(|s| self.mention(&s.uid)).collect(),
        }
    }

    fn hit(&self, chat: &ConversationRow, m: &Message) -> HitOut {
        HitOut {
            chat_id: chat.id.clone(),
            chat_name: self.chat(chat),
            message_id: m.id.clone(),
            time: copy_stamp(m.ts),
            timestamp_ms: m.ts,
            from_me: m.mine,
            sender: self.sender(m),
            text: message_text(m),
        }
    }
}

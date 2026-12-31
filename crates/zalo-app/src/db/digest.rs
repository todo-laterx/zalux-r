//! Lọc và đếm tin cho cầu MCP. Chỉ đọc, chạy trên kết nối nền nên không chiếm chỗ của giao diện. Mọi hàm ở đây đều
//! bỏ tin đã ẩn, đã xoá, trong Thùng rác, đã thu hồi và dòng thông báo của nhóm (thêm người, đổi tên).
use super::{decode_action_text, deleted_msg_ids_from_conn, is_deleted, should_decode_text, Db};
use rusqlite::{params, Row};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const COLUMNS: &str = "id, thread_id, direction, COALESCE(sender,''), COALESCE(sender_uid,''), ts, \
     COALESCE(msg_type,''), COALESCE(msg_id,''), COALESCE(cli_msg_id,''), text, COALESCE(content,'')";
const VISIBLE: &str = "COALESCE(hidden,0) = 0 AND COALESCE(trashed,0) = 0 \
     AND COALESCE(msg_type,'') NOT IN ('chat.delete','chat.text.delete','chat.undo','recall','group.event')";

/// Mã của lần đánh số tin hiện tại, đổi mỗi khi tin bị xoá sạch và số dòng đếm lại từ đầu.
pub(super) const NUMBERING_KEY: &str = "messages_numbering";

/// Số dòng đọc mỗi đợt. Hết đợt thì nhả kết nối nền ra cho khung xem ảnh và các việc khác dùng chung.
const BATCH: usize = 500;

/// Phần đầu của một dòng tin, đủ để quyết định có lấy hay không mà chưa phải đọc nội dung.
#[derive(Clone, Debug)]
pub struct Head {
    pub row_id: i64,
    pub thread_id: String,
    pub mine: bool,
    pub sender: String,
    pub sender_uid: String,
    pub ts: i64,
    kind: String,
    msg_id: String,
    cli_id: String,
}

/// Khoảng thời gian, mili giây: từ `from` tới trước `to`.
#[derive(Clone, Copy, Debug)]
pub struct Span {
    pub from: i64,
    pub to: i64,
}

impl Db {
    /// Tối đa `limit` tin mới nhất trong khoảng, mới trước cũ sau. Tin cùng mốc giờ với tin cuối (album) được lấy
    /// đủ, để lượt sau lật trang theo giờ không bỏ sót.
    pub fn pick_messages(
        &self,
        thread_id: &str,
        span: Span,
        limit: usize,
        mut wanted: impl FnMut(&Head) -> bool,
    ) -> Result<Vec<Value>, String> {
        let mut out: Vec<Value> = Vec::new();
        self.walk(thread_id, span, |head, row| {
            if out.len() >= limit && out.last().and_then(|v| v["ts"].as_i64()) != Some(head.ts) {
                return Ok(false);
            }
            if wanted(head) {
                out.push(message(head, row)?);
            }
            Ok(true)
        })?;
        Ok(out)
    }

    /// Duyệt mọi tin trong khoảng mà không đọc nội dung, để đếm.
    pub fn tally_messages(&self, thread_id: &str, span: Span, mut count: impl FnMut(&Head)) -> Result<(), String> {
        self.walk(thread_id, span, |head, _| {
            count(head);
            Ok(true)
        })
    }

    fn walk(
        &self,
        thread_id: &str,
        span: Span,
        mut visit: impl FnMut(&Head, &Row) -> rusqlite::Result<bool>,
    ) -> Result<(), String> {
        let deleted = self.with_bg_read(|conn| deleted_msg_ids_from_conn(conn, thread_id))?;
        let sql = format!(
            "SELECT {COLUMNS} FROM messages WHERE thread_id = ?1 AND ts >= ?2 AND ts < ?3 AND (ts, id) < (?4, ?5) \
             AND {VISIBLE} ORDER BY ts DESC, id DESC LIMIT ?6"
        );
        let mut at = (i64::MAX, i64::MAX);
        loop {
            let (read, stopped) = self
                .with_bg_read(|conn| -> rusqlite::Result<(usize, bool)> {
                    let mut stmt = conn.prepare_cached(&sql)?;
                    let mut rows = stmt.query(params![thread_id, span.from, span.to, at.0, at.1, BATCH as i64])?;
                    let mut read = 0;
                    while let Some(row) = rows.next()? {
                        let head = head(row)?;
                        (read, at) = (read + 1, (head.ts, head.row_id));
                        if !self.is_gone(&deleted, &head) && !visit(&head, row)? {
                            return Ok((read, true));
                        }
                    }
                    Ok((read, false))
                })?
                .map_err(|e| e.to_string())?;
            if stopped || read < BATCH {
                return Ok(());
            }
        }
    }

    /// Tối đa `limit` tin vào CSDL sau dòng `after`, theo thứ tự vào, kèm số dòng của từng tin.
    pub fn messages_after_row(
        &self,
        after: i64,
        limit: usize,
        threads: &HashSet<String>,
    ) -> Result<Vec<(i64, Value)>, String> {
        self.with_bg_read(|conn| {
            let mut deleted: HashMap<String, HashSet<String>> = HashMap::new();
            let mut stmt = conn
                .prepare_cached(&format!("SELECT {COLUMNS} FROM messages WHERE id > ?1 AND {VISIBLE} ORDER BY id"))?;
            let mut rows = stmt.query(params![after])?;
            let mut out = Vec::new();
            while out.len() < limit {
                let Some(row) = rows.next()? else { break };
                let head = head(row)?;
                if !threads.contains(&head.thread_id) {
                    continue;
                }
                let gone = deleted
                    .entry(head.thread_id.clone())
                    .or_insert_with(|| deleted_msg_ids_from_conn(conn, &head.thread_id));
                if !self.is_gone(gone, &head) {
                    out.push((head.row_id, message(&head, row)?));
                }
            }
            Ok(out)
        })?
        .map_err(|e: rusqlite::Error| e.to_string())
    }

    /// Số dòng tin chỉ so được với nhau khi mã này chưa đổi.
    pub fn message_numbering(&self) -> String {
        self.setting(NUMBERING_KEY).unwrap_or_default()
    }

    /// Số dòng tin lớn nhất của các hội thoại này, `0` nếu chưa có tin nào.
    pub fn last_message_row(&self, threads: &HashSet<String>) -> Result<i64, String> {
        self.with_bg_read(|conn| {
            let mut stmt = conn.prepare_cached("SELECT COALESCE(MAX(id),0) FROM messages WHERE thread_id = ?1")?;
            let mut last = 0;
            for thread in threads {
                last = last.max(stmt.query_row(params![thread], |r| r.get(0))?);
            }
            Ok(last)
        })?
        .map_err(|e: rusqlite::Error| e.to_string())
    }

    /// Các tin còn xem được trong số `ids` của một hội thoại, xếp theo id máy chủ.
    pub fn visible_messages_by_id(&self, thread_id: &str, ids: &[String]) -> Result<HashMap<String, Value>, String> {
        self.with_bg_read(|conn| {
            let deleted = deleted_msg_ids_from_conn(conn, thread_id);
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM messages WHERE msg_id = ?1 AND msg_id IS NOT NULL AND +thread_id = ?2 \
                 AND {VISIBLE} LIMIT 1"
            ))?;
            let mut out = HashMap::new();
            for id in ids.iter().filter(|id| !id.is_empty()) {
                let mut rows = stmt.query(params![id, thread_id])?;
                if let Some(row) = rows.next()? {
                    let head = head(row)?;
                    if !self.is_gone(&deleted, &head) {
                        out.insert(id.clone(), message(&head, row)?);
                    }
                }
            }
            Ok(out)
        })?
        .map_err(|e: rusqlite::Error| e.to_string())
    }

    fn is_gone(&self, deleted: &HashSet<String>, h: &Head) -> bool {
        is_deleted(deleted, &h.msg_id, &h.cli_id)
            || self.is_message_deleted(&h.thread_id, Some(&h.msg_id), Some(&h.cli_id), h.ts)
    }
}

fn head(r: &Row) -> rusqlite::Result<Head> {
    Ok(Head {
        row_id: r.get(0)?,
        thread_id: r.get(1)?,
        mine: r.get::<_, String>(2)? == "me",
        sender: r.get(3)?,
        sender_uid: r.get(4)?,
        ts: r.get(5)?,
        kind: r.get(6)?,
        msg_id: r.get(7)?,
        cli_id: r.get(8)?,
    })
}

/// Cùng hình dạng với dòng của `Db::history`, để `message_from_row` đọc được.
fn message(h: &Head, r: &Row) -> rusqlite::Result<Value> {
    let (mut text, content): (String, String) = (r.get(9)?, r.get(10)?);
    if should_decode_text(&h.kind, &content, &text) {
        if let Some(decoded) = decode_action_text(&h.kind, &content, &text).filter(|t| !t.trim().is_empty()) {
            text = decoded;
        }
    }
    Ok(json!({
        "thread_id": h.thread_id,
        "from": if h.mine { "me" } else { "them" },
        "text": text,
        "sender": h.sender,
        "senderUid": h.sender_uid,
        "ts": h.ts,
        "msg_type": h.kind,
        "content": content,
        "msgId": h.msg_id,
        "cliMsgId": h.cli_id,
    }))
}

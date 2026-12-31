//! Lọc tin theo người và ngày, tin mới từ lần đọc trước, thống kê. Cùng chốt quyền với [`Access`]: chỉ hội thoại người
//! dùng cho phép, và kiểm lại sau khi đọc xong.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use serde::Serialize;
use serde_json::Value;
use zalo_app::db::digest::{Head, Span};
use zalo_app::db::{fold_vi_diacritics, ConversationRow, Db};

use super::access::{allowed_chats, Access, Deny, MessageOut, Names, QuoteOut, READ_MAX};
use super::clock::{parse_clock, parse_day, stamp};
use crate::api::{message_from_row, Message};
use crate::ui::common::copy_stamp;

const NAME_MAX_CHARS: usize = 100;
const QUOTE_MAX_CHARS: usize = 300;
pub const STATS_MAX: usize = 200;

#[derive(Debug, PartialEq, Serialize)]
pub struct FoundOut {
    pub chat_id: String,
    pub chat_name: String,
    #[serde(flatten)]
    pub message: MessageOut,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct FoundPageOut {
    /// Cũ trước mới sau.
    pub messages: Vec<FoundOut>,
    /// Truyền lại vào `before_ms` để lấy tiếp tin cũ hơn; `null` là đã hết.
    pub next_before_ms: Option<i64>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct NewOut {
    pub messages: Vec<FoundOut>,
    /// Truyền lại ở lần gọi sau, xem [`Mark`].
    pub cursor: String,
    pub has_more: bool,
    /// Mốc đưa vào không dùng tiếp được nên bắt đầu lại từ bây giờ; tin ở giữa không nằm trong kết quả này.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub restarted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupBy {
    Day,
    Hour,
    Sender,
    Chat,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct CountOut {
    /// Ngày `YYYY-MM-DD`, giờ `00`-`23`, `sender_id` hoặc `chat_id`.
    pub key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub messages: usize,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct StatsOut {
    pub total: usize,
    pub from_me: usize,
    pub first_at: String,
    pub last_at: String,
    pub rows: Vec<CountOut>,
    /// Có nhiều dòng hơn mức trả về.
    pub truncated: bool,
}

/// Bộ lọc AI đưa vào, còn nguyên chữ.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub chat_id: Option<String>,
    pub sender: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
}

/// `needle` xuất hiện trong `name`, không phân biệt hoa thường và dấu.
pub fn name_matches(name: &str, needle: &str) -> bool {
    fold_vi_diacritics(name).contains(&fold_vi_diacritics(needle.trim()))
}

fn span(filter: &Filter) -> Result<Span, Deny> {
    let given = |v: &Option<String>| v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let from = match given(&filter.since) {
        Some(s) => parse_day(&s, false).or_else(|| parse_clock(&s)).ok_or(Deny::BadRange)?,
        None => 0,
    };
    // Chỉ ghi ngày thì lấy trọn ngày đó.
    let to = match given(&filter.until) {
        Some(s) => parse_day(&s, true).or_else(|| parse_clock(&s)).ok_or(Deny::BadRange)?,
        None => i64::MAX,
    };
    if from < to { Ok(Span { from, to }) } else { Err(Deny::BadRange) }
}

/// Tên người gửi theo mã, tra thêm tên ghi sẵn trong tin: người đã rời nhóm có thể không có trong danh bạ tên.
struct People<'a> {
    names: &'a Names,
    from_messages: HashMap<String, String>,
}

impl<'a> People<'a> {
    /// Duyệt cả lịch sử chứ không theo khoảng ngày, vì tên có thể chỉ nằm ở tin ngoài khoảng.
    fn load(db: &Db, names: &'a Names, chats: &[ConversationRow]) -> Result<Self, Deny> {
        let mut from_messages: HashMap<String, String> = HashMap::new();
        for chat in chats {
            db.tally_messages(&chat.id, Span { from: 0, to: i64::MAX }, |h| {
                let (uid, name) = (h.sender_uid.trim(), h.sender.trim());
                if h.mine || uid.is_empty() || name.is_empty() || name == uid || from_messages.contains_key(uid) {
                    return;
                }
                if names.person(chat, uid) == uid {
                    from_messages.insert(uid.to_string(), names.person(chat, name));
                }
            })
            .map_err(|_| Deny::Storage)?;
        }
        Ok(Self { names, from_messages })
    }

    fn name(&self, chat: &ConversationRow, id: &str) -> String {
        self.from_messages.get(id).cloned().unwrap_or_else(|| self.names.person(chat, id))
    }
}

/// Người gửi cần tìm: `me`, một `sender_id`, hoặc một phần tên.
struct Who<'a> {
    asked: Option<String>,
    people: &'a People<'a>,
}

impl<'a> Who<'a> {
    fn asked(sender: &Option<String>) -> Result<Option<String>, Deny> {
        let asked = sender.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        if asked.as_ref().is_some_and(|s| s.chars().count() > NAME_MAX_CHARS) {
            return Err(Deny::BadQuery);
        }
        Ok(asked)
    }

    fn wants(&self, chat: &ConversationRow, h: &Head, seen: &mut HashMap<String, bool>) -> bool {
        let Some(asked) = &self.asked else {
            return true;
        };
        if h.mine || asked == "me" {
            return h.mine && asked == "me";
        }
        let id = sender_id(chat, &h.sender_uid, &h.sender);
        if let Some(known) = seen.get(&id) {
            return *known;
        }
        let hit = id == *asked || name_matches(&self.people.name(chat, &id), asked);
        seen.insert(id, hit);
        hit
    }
}

/// Mã người gửi, dùng chung cho lọc, đếm và tin trả về. Tin 1-1 cũ có thể không ghi người gửi, khi đó là người đang
/// chat; tin nhóm cũ có thể chỉ có tên.
fn sender_id(chat: &ConversationRow, uid: &str, sender: &str) -> String {
    [uid, sender]
        .into_iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .map_or_else(|| if chat.conv_type == "group" { String::new() } else { chat.id.clone() }, str::to_string)
}

/// Đổi tin thành dạng trả cho AI, kèm câu được trả lời. Câu đó đọc lại từ CSDL chứ không lấy phần trích nằm trong tin:
/// phần trích có thể là chữ của tin đã thu hồi hoặc đã ẩn.
pub fn with_quotes(db: &Db, names: &Names, chat: &ConversationRow, messages: &[Message]) -> Vec<MessageOut> {
    let ids: HashSet<String> =
        messages.iter().filter_map(|m| m.quote.as_ref()).map(|q| q.msg_id.clone()).collect();
    let ids: Vec<String> = ids.into_iter().collect();
    let quoted = db.visible_messages_by_id(&chat.id, &ids).unwrap_or_default();
    let render = |m: &Message| {
        let mut out = names.message(m);
        if !m.mine {
            out.sender_id = sender_id(chat, &m.sender_uid, &m.sender);
            if out.sender.is_empty() {
                out.sender = names.person(chat, &out.sender_id);
            }
        }
        out.reply_to = quoted.get(&out.reply_to_message_id).map(|row| {
            let original = names.message(&message_from_row(row));
            QuoteOut {
                sender: original.sender,
                text: original.text.chars().take(QUOTE_MAX_CHARS).collect(),
                attachment: original.attachment.map(|a| a.kind).unwrap_or_default(),
            }
        });
        out
    };
    messages.iter().map(render).collect()
}

impl Access {
    fn chosen(db: &Db, chat_id: Option<&str>) -> Result<Vec<ConversationRow>, Deny> {
        match chat_id.map(str::trim).filter(|id| !id.is_empty()) {
            Some(id) => Ok(vec![Self::authorize(db, id)?]),
            None => Ok(allowed_chats(db)),
        }
    }

    fn still_allowed(db: &Db) -> HashSet<String> {
        allowed_chats(db).into_iter().map(|c| c.id).collect()
    }

    pub fn find_messages(
        &self,
        filter: &Filter,
        before_ms: Option<i64>,
        limit: usize,
    ) -> Result<FoundPageOut, Deny> {
        let limit = limit.clamp(1, READ_MAX);
        let mut span = span(filter)?;
        span.to = span.to.min(before_ms.unwrap_or(i64::MAX));
        self.guarded(|db| {
            let names = Names::load(db);
            let asked = Who::asked(&filter.sender)?;
            let chats = Self::chosen(db, filter.chat_id.as_deref())?;
            let by_name = asked.as_deref().is_some_and(|s| s != "me");
            let people = People::load(db, &names, if by_name { &chats } else { &[] })?;
            let who = Who { asked, people: &people };
            let mut found: Vec<Picked> = Vec::new();
            for (at, chat) in chats.iter().enumerate() {
                let mut seen = HashMap::new();
                // Lấy dư một tin để biết còn tin cũ hơn hay không.
                let rows = db
                    .pick_messages(&chat.id, span, limit + 1, |h| who.wants(chat, h, &mut seen))
                    .map_err(|_| Deny::Storage)?;
                found.extend(rows.into_iter().map(|row| (at, row)));
            }
            let still = Self::still_allowed(db);
            found.retain(|(at, _)| still.contains(&chats[*at].id));
            let ts = |f: &Picked| f.1["ts"].as_i64().unwrap_or_default();
            found.sort_by_key(|f| std::cmp::Reverse(ts(f)));
            // Không cắt giữa các tin cùng mốc giờ, nếu không trang sau sẽ bỏ sót.
            let mut end = limit.min(found.len());
            while end > 0 && end < found.len() && ts(&found[end]) == ts(&found[end - 1]) {
                end += 1;
            }
            let next_before_ms = (end < found.len()).then(|| ts(&found[end - 1]));
            found.truncate(end);
            found.reverse();
            let messages = found_out(db, &names, &chats, &found);
            Ok(FoundPageOut { messages, next_before_ms })
        })
    }

    /// Tin vào máy sau `cursor`, theo thứ tự vào. Chưa có `cursor` thì chỉ trả mốc hiện tại.
    pub fn new_messages(&self, cursor: Option<&str>, limit: usize) -> Result<NewOut, Deny> {
        let limit = limit.clamp(1, READ_MAX);
        self.guarded(|db| {
            let chats = Self::chosen(db, None)?;
            let ids: HashSet<String> = chats.iter().map(|c| c.id.clone()).collect();
            let last = db.last_message_row(&ids).map_err(|_| Deny::Storage)?;
            let scope = scope(db, self.token(), &ids);
            let mark = |row: i64| Mark { row, scope }.to_string();
            let Some(after) = cursor.and_then(Mark::parse).filter(|m| m.scope == scope).map(|m| m.row) else {
                return Ok(NewOut {
                    messages: Vec::new(),
                    cursor: mark(last),
                    has_more: false,
                    restarted: cursor.is_some(),
                });
            };
            let mut rows = db.messages_after_row(after, limit + 1, &ids).map_err(|_| Deny::Storage)?;
            let has_more = rows.len() > limit;
            rows.truncate(limit);
            let cursor = mark(rows.last().map_or(after, |(id, _)| *id));
            let names = Names::load(db);
            let still = Self::still_allowed(db);
            let place = |row: &Value| chats.iter().position(|c| row["thread_id"] == c.id.as_str());
            let found: Vec<Picked> = rows
                .into_iter()
                .filter_map(|(_, row)| Some((place(&row)?, row)))
                .filter(|(at, _)| still.contains(&chats[*at].id))
                .collect();
            let messages = found_out(db, &names, &chats, &found);
            Ok(NewOut { messages, cursor, has_more, restarted: false })
        })
    }

    pub fn message_stats(&self, filter: &Filter, group_by: GroupBy) -> Result<StatsOut, Deny> {
        let span = span(filter)?;
        self.guarded(|db| {
            let names = Names::load(db);
            let asked = Who::asked(&filter.sender)?;
            let chats = Self::chosen(db, filter.chat_id.as_deref())?;
            let by_name = group_by == GroupBy::Sender || asked.as_deref().is_some_and(|s| s != "me");
            let people = People::load(db, &names, if by_name { &chats } else { &[] })?;
            let who = Who { asked, people: &people };
            let mut sum = Tally { first: i64::MAX, ..Default::default() };
            let mut counts: BTreeMap<String, (String, usize)> = BTreeMap::new();
            for chat in chats {
                let t = tally(db, &chat, span, &who, group_by)?;
                // Bị ẩn hay rút quyền trong lúc đếm thì bỏ cả hội thoại; đọc lỗi thì báo lỗi, đừng trả số thiếu.
                match Self::authorize(db, &chat.id) {
                    Ok(_) => {}
                    Err(Deny::ChatUnavailable) => continue,
                    Err(e) => return Err(e),
                }
                sum = Tally {
                    total: sum.total + t.total,
                    from_me: sum.from_me + t.from_me,
                    first: sum.first.min(t.first),
                    last: sum.last.max(t.last),
                    by_key: HashMap::new(),
                };
                for (key, n) in t.by_key {
                    let name = match group_by {
                        GroupBy::Sender if key != "me" => people.name(&chat, &key),
                        GroupBy::Chat => names.chat(&chat),
                        _ => String::new(),
                    };
                    counts.entry(key).or_insert((name, 0)).1 += n;
                }
            }
            let Tally { total, from_me, first, last, .. } = sum;
            let (rows, truncated) = ranked(counts, group_by);
            let at = |ts: i64| if total == 0 { String::new() } else { copy_stamp(ts) };
            Ok(StatsOut { total, from_me, first_at: at(first), last_at: at(last), rows, truncated })
        })
    }
}

/// Mốc đọc tin mới, viết thành `<số dòng>-<phạm vi>`. Khác phạm vi thì số dòng không còn nghĩa: vừa cấp quyền thêm một
/// hội thoại thì tin cũ của nó cũng nằm sau mốc, còn đánh số lại thì tin mới có thể nằm trước mốc.
#[derive(Clone, Copy)]
struct Mark {
    row: i64,
    scope: u64,
}

impl Mark {
    fn parse(s: &str) -> Option<Self> {
        let (row, scope) = s.trim().split_once('-')?;
        Some(Self { row: row.parse().ok()?, scope: u64::from_str_radix(scope, 16).ok()? })
    }
}

impl std::fmt::Display for Mark {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}-{:016x}", self.row, self.scope)
    }
}

fn scope(db: &Db, token: &str, chats: &HashSet<String>) -> u64 {
    let mut ids: Vec<&String> = chats.iter().collect();
    ids.sort_unstable();
    let mut hash = DefaultHasher::new();
    (token, db.message_numbering(), ids).hash(&mut hash);
    hash.finish()
}

/// Số đếm của một hội thoại, hoặc cộng dồn của nhiều hội thoại.
#[derive(Default)]
struct Tally {
    total: usize,
    from_me: usize,
    first: i64,
    last: i64,
    by_key: HashMap<String, usize>,
}

fn tally(db: &Db, chat: &ConversationRow, span: Span, who: &Who, group_by: GroupBy) -> Result<Tally, Deny> {
    let mut t = Tally { first: i64::MAX, ..Default::default() };
    let mut seen = HashMap::new();
    db.tally_messages(&chat.id, span, |h| {
        if !who.wants(chat, h, &mut seen) {
            return;
        }
        t.total += 1;
        t.from_me += usize::from(h.mine);
        (t.first, t.last) = (t.first.min(h.ts), t.last.max(h.ts));
        let key = match group_by {
            GroupBy::Day => stamp(h.ts).chars().take(10).collect(),
            GroupBy::Hour => stamp(h.ts).chars().skip(11).take(2).collect(),
            GroupBy::Sender if h.mine => "me".to_string(),
            GroupBy::Sender => sender_id(chat, &h.sender_uid, &h.sender),
            GroupBy::Chat => chat.id.clone(),
        };
        *t.by_key.entry(key).or_default() += 1;
    })
    .map_err(|_| Deny::Storage)?;
    Ok(t)
}

/// Xếp và cắt còn `STATS_MAX` dòng: theo ngày thì giữ những ngày gần nhất, còn lại giữ dòng nhiều tin nhất.
fn ranked(counts: BTreeMap<String, (String, usize)>, group_by: GroupBy) -> (Vec<CountOut>, bool) {
    let mut rows: Vec<CountOut> =
        counts.into_iter().map(|(key, (name, messages))| CountOut { key, name, messages }).collect();
    let extra = rows.len().saturating_sub(STATS_MAX);
    if group_by == GroupBy::Day {
        rows.drain(..extra);
    } else if group_by != GroupBy::Hour {
        rows.sort_by_key(|r| std::cmp::Reverse(r.messages));
        rows.truncate(STATS_MAX);
    }
    (rows, extra > 0)
}

/// Một dòng tin và vị trí hội thoại của nó.
type Picked = (usize, Value);

/// Dựng tin trả về theo đúng thứ tự đã chọn, mỗi hội thoại chỉ tra câu được trả lời một lần.
fn found_out(db: &Db, names: &Names, chats: &[ConversationRow], found: &[Picked]) -> Vec<FoundOut> {
    let mut by_chat: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, (at, _)) in found.iter().enumerate() {
        by_chat.entry(*at).or_default().push(i);
    }
    let mut out: Vec<(usize, FoundOut)> = Vec::with_capacity(found.len());
    for (at, places) in by_chat {
        let chat = &chats[at];
        let messages: Vec<Message> = places.iter().map(|i| message_from_row(&found[*i].1)).collect();
        let rendered = with_quotes(db, names, chat, &messages).into_iter().map(|message| FoundOut {
            chat_id: chat.id.clone(),
            chat_name: names.chat(chat),
            message,
        });
        out.extend(places.into_iter().zip(rendered));
    }
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, f)| f).collect()
}

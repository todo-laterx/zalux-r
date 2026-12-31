use super::super::clock::parse_day;
use super::super::insight::{Filter, GroupBy, NewOut};
use super::*;

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

/// 01/03/2024 00:00 theo giờ máy, để mốc ngày không phụ thuộc múi giờ của máy chạy test.
fn march(day: i64, hour: i64) -> i64 {
    parse_day("2024-03-01", false).unwrap() + (day - 1) * DAY + hour * HOUR
}

fn from(db: &Db, tid: &str, who: &str, id: &str, ts: i64, text: &str) {
    let direction = if who == "me" { "me" } else { "them" };
    assert!(db.cache_message(tid, direction, who, text, ts, Some(id), None, "webchat", ""));
}

/// Hai hội thoại được phép (`open`, nhóm `team`), cùng `shut` và `secret` không được đọc.
fn busy() -> FakeBackend {
    let b = backend();
    b.db.remember_conversation("team", "Nhóm bán hàng", "", "group");
    set_chat_readable(&b.db, "team", true).unwrap();
    b.db.remember_user("901", "Chị Hoa");
    b.db.remember_user("902", "Bác Tư");
    from(&b.db, "team", "901", "t1", march(1, 9), "hoa ngày một");
    from(&b.db, "team", "902", "t2", march(1, 10), "tư ngày một");
    from(&b.db, "open", "901", "o1", march(2, 9), "hoa ngày hai");
    from(&b.db, "team", "me", "t3", march(3, 9), "tôi ngày ba");
    from(&b.db, "team", "901", "t4", march(3, 23), "hoa cuối ngày ba");
    from(&b.db, "shut", "901", "s1", march(2, 9), "chưa cấp quyền");
    from(&b.db, "secret", "901", "x1", march(2, 9), "đang ẩn");
    b
}

fn filter(sender: &str, since: &str, until: &str) -> Filter {
    let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
    Filter { chat_id: None, sender: some(sender), since: some(since), until: some(until) }
}

fn texts(a: &Access, f: &Filter) -> Vec<String> {
    a.find_messages(f, None, 50).unwrap().messages.into_iter().map(|m| m.message.text).collect()
}

#[test]
fn finds_one_person_across_allowed_chats_only() {
    let (a, _, _) = access(busy());
    let hoa = ["hoa ngày một", "hoa ngày hai", "hoa cuối ngày ba"];
    for sender in ["901", "chi hoa", "HOA"] {
        assert_eq!(texts(&a, &filter(sender, "2024-03-01", "")), hoa, "{sender}");
    }
    assert_eq!(texts(&a, &filter("me", "", "")), ["tôi ngày ba"]);
    assert!(texts(&a, &filter("không có ai", "", "")).is_empty());
}

#[test]
fn a_day_in_until_includes_the_whole_day() {
    let (a, _, _) = access(busy());
    assert_eq!(texts(&a, &filter("", "2024-03-02", "2024-03-03")).len(), 3);
    assert_eq!(texts(&a, &filter("", "2024-03-03", "2024-03-03 12:00")), ["tôi ngày ba"]);
    for (since, until) in [("hôm qua", ""), ("2024-13-01", ""), ("2024-03-05", "2024-03-01")] {
        assert_eq!(a.find_messages(&filter("", since, until), None, 5).unwrap_err(), Deny::BadRange, "{since}");
        assert_eq!(a.message_stats(&filter("", since, until), GroupBy::Day).unwrap_err(), Deny::BadRange);
    }
}

#[test]
fn paging_back_returns_everything_once_even_with_equal_times() {
    let b = busy();
    for n in 0..5 {
        from(&b.db, "team", "902", &format!("a{n}"), march(2, 12), &format!("album {n}"));
    }
    let (a, _, _) = access(b);
    let (mut seen, mut before) = (Vec::new(), None);
    for _ in 0..20 {
        let page = a.find_messages(&filter("", "2024-03-01", ""), before, 2).unwrap();
        seen.extend(page.messages.into_iter().map(|m| m.message.message_id));
        before = page.next_before_ms;
        if before.is_none() {
            break;
        }
    }
    let unique: std::collections::HashSet<_> = seen.iter().collect();
    assert_eq!((seen.len(), unique.len()), (10, 10), "{seen:?}");
}

#[test]
fn hidden_trashed_recalled_and_expired_messages_are_neither_found_nor_counted() {
    let b = busy();
    b.db.set_message_hidden("team", "t1", "", march(1, 9), true).unwrap();
    b.db.set_message_trashed("team", "t2", "", march(1, 10), true).unwrap();
    assert_eq!(b.db.recall_messages_by_ids(&["t4".into()]), 1);
    let (a, _, _) = access(b);
    let all = filter("", "2024-03-01", "");
    assert_eq!(texts(&a, &all), ["hoa ngày hai", "tôi ngày ba"]);
    assert_eq!(a.message_stats(&all, GroupBy::Chat).unwrap().total, 2);
}

#[test]
fn stats_count_by_day_sender_and_chat() {
    let (a, _, _) = access(busy());
    let all = filter("", "2024-03-01", "");
    let rows = |by| {
        let s = a.message_stats(&all, by).unwrap();
        assert_eq!((s.total, s.from_me, s.truncated), (5, 1, false));
        s.rows.into_iter().map(|r| (r.key, r.name, r.messages)).collect::<Vec<_>>()
    };
    let row = |k: &str, n: &str, c| (k.to_string(), n.to_string(), c);
    assert_eq!(rows(GroupBy::Day), [row("2024-03-01", "", 2), row("2024-03-02", "", 1), row("2024-03-03", "", 2)]);
    assert_eq!(rows(GroupBy::Sender), [row("901", "Chị Hoa", 3), row("902", "Bác Tư", 1), row("me", "", 1)]);
    assert_eq!(rows(GroupBy::Chat), [row("team", "Nhóm bán hàng", 4), row("open", "Lan", 1)]);
    assert_eq!(rows(GroupBy::Hour)[0], row("09", "", 3));
    let none = a.message_stats(&filter("901", "2025-01-01", ""), GroupBy::Day).unwrap();
    assert_eq!((none.total, none.first_at.as_str(), none.rows.len()), (0, "", 0));
}

#[test]
fn group_notices_are_neither_found_nor_counted() {
    let b = busy();
    add_kind(&b.db, "team", "n1", march(2, 1), "Hoa đã thêm Tư vào nhóm", "group.event", "");
    let (a, _, _) = access(b);
    let all = filter("", "2024-03-01", "");
    assert!(!texts(&a, &all).iter().any(|t| t.contains("đã thêm")));
    assert_eq!(a.message_stats(&all, GroupBy::Day).unwrap().total, 5);
}

#[test]
fn long_chats_are_read_in_full_across_batches() {
    let b = busy();
    // Nhiều hơn hai đợt đọc, có đoạn dài cùng một mốc giờ nằm vắt qua ranh giới đợt.
    for n in 0..1_200_i64 {
        let ts = march(10, 0) + if (400..700).contains(&n) { 400 } else { n } * 1_000;
        from(&b.db, "team", "902", &format!("b{n}"), ts, &format!("tin {n}"));
    }
    let (a, _, _) = access(b);
    let stats = a.message_stats(&filter("902", "2024-03-10", ""), GroupBy::Sender).unwrap();
    assert_eq!((stats.total, stats.rows[0].messages), (1_200, 1_200));
}

#[test]
fn every_message_carries_a_sender_id_that_works_as_a_filter() {
    let b = busy();
    // Dữ liệu cũ: tin nhóm chỉ có tên, tin 1-1 không ghi người gửi.
    from(&b.db, "team", "Dì Sáu", "old1", march(6, 1), "tin chỉ có tên");
    assert!(b.db.cache_message("open", "them", "", "tin trống người gửi", march(6, 2), Some("old2"), None, "webchat", ""));
    let (a, _, _) = access(b);
    for m in a.find_messages(&filter("", "2024-03-01", ""), None, 50).unwrap().messages {
        let m = m.message;
        let sender = if m.from_me { "me" } else { m.sender_id.as_str() };
        assert!(!sender.is_empty() && !m.sender.is_empty(), "{}", m.text);
        assert!(texts(&a, &filter(sender, "", "")).contains(&m.text), "{sender}");
    }
}

#[test]
fn new_messages_come_once_in_order_and_skip_other_chats() {
    let (a, b, _) = access(busy());
    let start = a.new_messages(None, 50).unwrap();
    assert!(start.messages.is_empty());
    assert_eq!(a.new_messages(Some(&start.cursor), 50).unwrap(), start);

    from(&b.db, "shut", "901", "s2", march(4, 9), "không được thấy");
    assert_eq!(a.new_messages(Some(&start.cursor), 50).unwrap(), start, "tin của hội thoại khác không làm đổi mốc");
    from(&b.db, "team", "901", "t5", march(4, 10), "mới một");
    // Tin cũ tới muộn vẫn phải có.
    from(&b.db, "open", "901", "o2", march(1, 1), "tới muộn");
    from(&b.db, "team", "902", "t6", march(4, 11), "mới hai");

    let ids = |o: &NewOut| {
        o.messages.iter().map(|m| m.message.message_id.clone()).collect::<Vec<_>>()
    };
    let one = a.new_messages(Some(&start.cursor), 2).unwrap();
    assert_eq!((ids(&one), one.has_more), (vec!["t5".to_string(), "o2".into()], true));
    let two = a.new_messages(Some(&one.cursor), 2).unwrap();
    assert_eq!((ids(&two), two.has_more), (vec!["t6".to_string()], false));
    for broken in ["", "12", "x-y", "-1-0", "7-0000000000000000"] {
        let reset = a.new_messages(Some(broken), 2).unwrap();
        assert_eq!((reset.messages.len(), &reset.cursor, reset.restarted), (0, &two.cursor, true), "{broken}");
    }
}

/// Mốc cũ phải bị từ chối, và mốc mới nhận được trong cùng lượt đó phải đọc tiếp được.
fn restarts(a: &Access, b: &FakeBackend, old: &str) -> String {
    let reset = a.new_messages(Some(old), 50).unwrap();
    assert_eq!((reset.messages.len(), reset.restarted), (0, true));
    from(&b.db, "team", "901", &format!("sau-{old}"), march(8, 1), "tin sau mốc");
    let next = a.new_messages(Some(&reset.cursor), 50).unwrap();
    assert_eq!((next.messages.len(), next.restarted), (1, false));
    next.cursor
}

#[test]
fn granting_a_chat_does_not_bring_its_old_messages_as_new() {
    let (a, b, _) = access(busy());
    let start = a.new_messages(None, 50).unwrap().cursor;
    set_chat_readable(&b.db, "shut", true).unwrap();
    let cursor = restarts(&a, &b, &start);
    // Cho lại hội thoại đã cho đọc thì không ảnh hưởng gì.
    set_chat_readable(&b.db, "shut", true).unwrap();
    assert!(!a.new_messages(Some(&cursor), 50).unwrap().restarted);
}

#[test]
fn a_cursor_from_before_a_wipe_is_not_reused() {
    let (a, b, _) = access(busy());
    let mut cursor = a.new_messages(None, 50).unwrap().cursor;
    for round in 0..2 {
        b.db.wipe_messages().unwrap();
        for n in 0..40 {
            from(&b.db, "team", "901", &format!("w{round}-{n}"), march(7, 1) + n, "đồng bộ lại");
        }
        cursor = restarts(&a, &b, &cursor);
    }
}

#[test]
fn a_sender_known_only_from_their_messages_is_found_and_counted_by_name() {
    let b = busy();
    let say = |tid: &str, sender: &str, id: &str, day| {
        assert!(b.db.cache_message_with_uid(tid, "them", sender, "777888999", id, march(day, 1), Some(id), None, "webchat", ""));
    };
    // Cùng một người: tin có tên, tin chỉ có mã, và tin ở hội thoại khác cũng chỉ có mã.
    say("team", "Dì Sáu", "q1", 6);
    say("team", "777888999", "q2", 7);
    say("open", "777888999", "q3", 8);
    let (a, _, _) = access(b);
    for sender in ["di sau", "777888999"] {
        assert_eq!(texts(&a, &filter(sender, "", "")), ["q1", "q2", "q3"], "{sender}");
        assert_eq!(texts(&a, &filter(sender, "2024-03-07", "")), ["q2", "q3"], "{sender}");
        assert_eq!(a.message_stats(&filter(sender, "", ""), GroupBy::Day).unwrap().total, 3, "{sender}");
    }
    let rows = a.message_stats(&filter("", "2024-03-07", ""), GroupBy::Sender).unwrap().rows;
    assert_eq!((rows[0].name.as_str(), rows[0].messages, rows.len()), ("Dì Sáu", 2, 1));
}

#[test]
fn chats_are_found_by_name_without_accents() {
    let (a, _, _) = access(busy());
    let ids = |name| a.list_chats(false, name).unwrap().into_iter().map(|c| c.chat_id).collect::<Vec<_>>();
    assert_eq!(ids("ban hang"), ["team"]);
    assert_eq!(ids(" LAN "), ["open"]);
    for hidden in ["bi mat", "binh"] {
        assert!(ids(hidden).is_empty(), "{hidden}");
    }
}

#[test]
fn quoted_text_comes_from_the_message_itself_and_only_while_visible() {
    let b = busy();
    b.db.remember_user("903", "Cô Bảy");
    let reply = |id: &str, to: &str| {
        let content = json!({
            "title": "trả lời",
            "mentions": [{"uid": "903", "pos": 0, "len": 3}, {"uid": "-1", "pos": 4, "len": 3}],
            "quote": { "ownerId": "901", "msg": "phần trích trong tin", "globalMsgId": to, "ts": 1_000 }
        });
        add_kind(&b.db, "team", id, march(5, id.len() as i64), "trả lời", "webchat", &content.to_string());
    };
    from(&b.db, "team", "902", "7001", march(4, 1), "câu còn thấy");
    from(&b.db, "team", "902", "7002", march(4, 2), "câu đã thu hồi");
    reply("r", "7001");
    reply("rr", "7002");
    let photo = json!({"href": PHOTO_URL, "thumb": PHOTO_URL}).to_string();
    add_kind(&b.db, "team", "7003", march(4, 3), "[Ảnh]", "chat.photo", &photo);
    reply("rrr", "7003");
    assert_eq!(b.db.recall_messages_by_ids(&["7002".into()]), 1);
    let (a, _, _) = access(b);

    let page = a.read_messages("team", None, 3).unwrap();
    assert_eq!(page.messages[2].reply_to.as_ref().unwrap().attachment, "image");
    let quote = page.messages[0].reply_to.as_ref().unwrap();
    assert_eq!((quote.sender.as_str(), quote.text.as_str()), ("Bác Tư", "câu còn thấy"));
    assert_eq!(page.messages[0].mentions, ["Cô Bảy", "everyone"]);
    assert_eq!((page.messages[1].reply_to_message_id.as_str(), &page.messages[1].reply_to), ("7002", &None));
    let json = serde_json::to_string(&page).unwrap();
    assert!(!json.contains("thu hồi") && !json.contains("phần trích"), "{json}");
}

#[test]
fn restricted_chats_and_a_closed_gate_block_the_new_tools_too() {
    let (a, b, gate) = access(busy());
    for chat in ["secret", "shut", "nope"] {
        let f = Filter { chat_id: Some(chat.into()), ..Default::default() };
        assert_eq!(a.find_messages(&f, None, 5).unwrap_err(), Deny::ChatUnavailable);
        assert_eq!(a.message_stats(&f, GroupBy::Day).unwrap_err(), Deny::ChatUnavailable);
    }
    b.db.sync_hidden_flags(&["secret".to_string(), "team".to_string()], None);
    assert_eq!(texts(&a, &filter("", "2024-03-01", "")), ["hoa ngày hai"]);
    gate.set(GateState::Locked);
    let f = Filter::default();
    assert_eq!(a.find_messages(&f, None, 5).unwrap_err(), Deny::Locked);
    assert_eq!(a.message_stats(&f, GroupBy::Day).unwrap_err(), Deny::Locked);
    assert_eq!(a.new_messages(None, 5).unwrap_err(), Deny::Locked);
}

//! Đổi giữa mốc mili giây và ngày giờ `YYYY-MM-DD HH:MM` theo giờ máy này, dùng cho đầu vào và kết quả của AI.

use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

fn to_ms(at: PrimitiveDateTime) -> Option<i64> {
    let guess = at.assume_offset(UtcOffset::local_offset_at(at.assume_utc()).ok()?);
    let exact = at.assume_offset(UtcOffset::local_offset_at(guess).ok()?);
    exact.unix_timestamp().checked_mul(1000)
}

fn parse_date(s: &str) -> Option<Date> {
    let mut d = s.splitn(3, '-').map(|n| n.parse::<u16>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let month = Month::try_from(u8::try_from(m).ok()?).ok()?;
    Date::from_calendar_date(y.into(), month, day.try_into().ok()?).ok()
}

/// Mốc của `YYYY-MM-DD HH:MM`.
pub fn parse_clock(s: &str) -> Option<i64> {
    let (date, clock) = s.trim().split_once([' ', 'T'])?;
    let mut c = clock.splitn(2, ':').map(|n| n.parse::<u8>().ok());
    let (h, min) = (c.next()??, c.next()??);
    to_ms(PrimitiveDateTime::new(parse_date(date)?, Time::from_hms(h, min, 0).ok()?))
}

/// Đầu ngày `YYYY-MM-DD`, hoặc đầu ngày kế tiếp nếu `end`.
pub fn parse_day(s: &str, end: bool) -> Option<i64> {
    let day = parse_date(s.trim())?;
    let day = if end { day.next_day()? } else { day };
    to_ms(PrimitiveDateTime::new(day, Time::MIDNIGHT))
}

/// Viết mốc thành `YYYY-MM-DD HH:MM`.
pub fn stamp(ms: i64) -> String {
    let local = || {
        let utc = OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).ok()?;
        Some(utc.to_offset(UtcOffset::local_offset_at(utc).ok()?))
    };
    let Some(d) = local() else {
        return String::new();
    };
    let (month, day) = (u8::from(d.month()), d.day());
    format!("{:04}-{month:02}-{day:02} {:02}:{:02}", d.year(), d.hour(), d.minute())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_and_day_round_trip() {
        let ms = parse_clock("2024-03-01 08:05").unwrap();
        assert_eq!(stamp(ms), "2024-03-01 08:05");
        assert_eq!(parse_clock("2024-03-01T08:05"), Some(ms));
        assert_eq!(parse_day("2024-02-29", true), parse_day("2024-03-01", false));
        for bad in ["", "2024-02-30", "2024-13-01", "hôm qua", "01/03/2024"] {
            assert_eq!(parse_day(bad, false), None, "{bad}");
        }
        assert_eq!(parse_clock("2024-03-01 24:00"), None);
    }
}

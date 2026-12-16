//! Compare legacy history timestamps at the millisecond precision used by the
//! original decision placement query. An invalid timestamp has no position.
use chrono::NaiveDate;

const EPOCH_JULIAN_MS: i64 = 210_866_760_000_000;
const LAST_JULIAN_MS: i64 = 464_269_060_799_999;
const DAY_MS: i64 = 86_400_000;

pub(super) fn julian_millis(at: &str, now: i64) -> Option<i64> {
    let at = at.split('\0').next()?;
    let time = calendar(at).or_else(|| {
        if at.eq_ignore_ascii_case("now")
            || at.eq_ignore_ascii_case("subsec")
            || at.eq_ignore_ascii_case("subsecond")
        {
            return EPOCH_JULIAN_MS.checked_add(now);
        }
        let days = at.trim_ascii().parse::<f64>().ok()?;
        (0.0..5_373_484.5)
            .contains(&days)
            .then(|| (days * DAY_MS as f64 + 0.5) as i64)
    })?;
    (0..=LAST_JULIAN_MS).contains(&time).then_some(time)
}

fn calendar(at: &str) -> Option<i64> {
    let (year, month, day, time) = if let Some((year, month, day, rest)) = date(at) {
        (
            year,
            month,
            day,
            rest.trim_start_matches(|c: char| c == 'T' || c.is_ascii_whitespace()),
        )
    } else {
        if at.is_empty() {
            return None;
        }
        (2000, 1, 1, at)
    };
    let midnight = NaiveDate::from_ymd_opt(year, month, 1)?
        .and_hms_opt(0, 0, 0)?
        .and_utc()
        .timestamp_millis()
        + EPOCH_JULIAN_MS
        + i64::from(day - 1) * DAY_MS;
    Some(midnight + if time.is_empty() { 0 } else { clock(time)? })
}

fn date(at: &str) -> Option<(i32, u32, u32, &str)> {
    let (sign, at) = at.strip_prefix('-').map_or((1, at), |rest| (-1, rest));
    let (year, month, day) = (
        digits(at.get(..4)?)?,
        digits(at.get(5..7)?)?,
        digits(at.get(8..10)?)?,
    );
    if at.get(4..5)? != "-"
        || at.get(7..8)? != "-"
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }
    Some((year as i32 * sign, month, day, at.get(10..)?))
}

fn clock(at: &str) -> Option<i64> {
    let hour = digits(at.get(..2)?)?;
    let minute = digits(at.get(3..5)?)?;
    if at.get(2..3)? != ":" || hour > 24 || minute > 59 {
        return None;
    }
    let mut rest = at.get(5..)?;
    let mut second = 0;
    let mut milliseconds = 0;
    if let Some(seconds) = rest.strip_prefix(':') {
        second = digits(seconds.get(..2)?)?;
        rest = seconds.get(2..)?;
        if let Some(fraction) = rest.strip_prefix('.') {
            let width = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if width == 0 {
                return None;
            }
            // Thousandths round to the nearest millisecond. SQLite caps
            // sub-millisecond input at .999 before this rounding.
            let fraction_ms = fraction[..width]
                .bytes()
                .take(4)
                .enumerate()
                .map(|(i, n)| u32::from(n - b'0') * [1_000, 100, 10, 1][i])
                .sum::<u32>();
            milliseconds = ((fraction_ms + 5) / 10).min(999);
            rest = &fraction[width..];
        }
    }
    if second > 59 || (hour == 24 && (minute != 0 || second != 0 || milliseconds != 0)) {
        return None;
    }
    let offset = timezone(rest.trim_ascii())?;
    Some(
        (i64::from(hour * 3_600 + minute * 60 + second) - offset) * 1_000 + i64::from(milliseconds),
    )
}

fn timezone(at: &str) -> Option<i64> {
    if at.is_empty() || at.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let (sign, at) = if let Some(rest) = at.strip_prefix('+') {
        (1, rest)
    } else {
        (-1, at.strip_prefix('-')?)
    };
    let hour = digits(at.get(..2)?)?;
    let minute = digits(at.get(3..5)?)?;
    if at.len() != 5 || at.get(2..3)? != ":" || hour > 14 || minute > 59 {
        return None;
    }
    Some(i64::from(hour * 3_600 + minute * 60) * sign)
}

fn digits(text: &str) -> Option<u32> {
    text.bytes()
        .all(|n| n.is_ascii_digit())
        .then(|| text.parse().ok())
        .flatten()
}

#[test]
fn legacy_timestamp_order_matches_sqlite() -> crate::CoreResult<()> {
    let sql = rusqlite::Connection::open_in_memory()?;
    for at in [
        "1970-01-01",
        "1970-01-01T00:00:00.1234Z",
        "1970-01-01 02:00:00.1235 +02:00",
        "1970-01-01 23:59:59.9999",
        "1970-01-01 24:00:00",
        "12:04z",
        "2400000.5",
        "1970-02-31",
        "-0020-03-05",
        "1970-01-01 24:00:01",
        "unknown",
        "2026-01-01T",
    ] {
        let expected = sql.query_row(
            "SELECT CAST(round(julianday(?) * 86400000) AS INTEGER)",
            [at],
            |row| row.get::<_, Option<i64>>(0),
        )?;
        assert_eq!(julian_millis(at, 0), expected, "{at}");
    }
    Ok(())
}

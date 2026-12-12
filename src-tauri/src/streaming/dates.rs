//! Reading the date styles streaming exports and tracker APIs use, to unix seconds (UTC). Times
//! without a zone are taken as UTC: being a few hours out never changes what was watched.

use once_cell::sync::Lazy;
use regex::Regex;

static ISO: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^(\d{4})[-/.](\d{1,2})[-/.](\d{1,2})(?:[T ]+(\d{1,2}):(\d{2})(?::(\d{2}))?)?").unwrap()
});
static SHORT: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^(\d{1,2})[-/.](\d{1,2})[-/.](\d{4}|\d{2})\b").unwrap());

/// Which of the first two numbers in `3/4/24` is the day. Netflix writes the account's locale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    MonthFirst,
    DayFirst,
}

/// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// A day with no time given, as midday UTC: midnight would read as the day before anywhere west
/// of Greenwich.
pub fn from_ymd(y: i64, m: i64, d: i64) -> Option<i64> {
    midnight(y, m, d).map(|t| t + 43_200)
}

fn midnight(y: i64, m: i64, d: i64) -> Option<i64> {
    let sane = (1990..=2200).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d);
    sane.then(|| days(y, m, d) * 86_400)
}

/// A year-first date, with an optional time.
pub fn parse(s: &str) -> Option<i64> {
    let c = ISO.captures(s.trim())?;
    let n = |i: usize| c.get(i).and_then(|m| m.as_str().parse::<i64>().ok());
    let (y, m, d) = (n(1)?, n(2)?, n(3)?);
    match n(4) {
        None => from_ymd(y, m, d),
        Some(h) => Some(midnight(y, m, d)? + h * 3600 + n(5).unwrap_or(0) * 60 + n(6).unwrap_or(0)),
    }
}

/// `3/4/24` style, or anything `parse` reads.
pub fn parse_short(s: &str, order: Order) -> Option<i64> {
    if let Some(t) = parse(s) {
        return Some(t);
    }
    let (a, b, y) = short_parts(s)?;
    match order {
        Order::MonthFirst => from_ymd(y, a, b),
        Order::DayFirst => from_ymd(y, b, a),
    }
}

fn short_parts(s: &str) -> Option<(i64, i64, i64)> {
    let c = SHORT.captures(s.trim())?;
    let y: i64 = c[3].parse().ok()?;
    Some((c[1].parse().ok()?, c[2].parse().ok()?, if y < 100 { 2000 + y } else { y }))
}

/// The order a whole column is written in: one date with a number above 12 settles it. Dots mean
/// day first; otherwise month first, which is what the default export uses.
pub fn order_of<'a>(dates: impl Iterator<Item = &'a str>) -> Order {
    let mut dotted = false;
    for s in dates {
        let Some((a, b, _)) = short_parts(s) else { continue };
        if a > 12 {
            return Order::DayFirst;
        }
        if b > 12 {
            return Order::MonthFirst;
        }
        dotted |= s.contains('.');
    }
    if dotted { Order::DayFirst } else { Order::MonthFirst }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_iso_dates_with_and_without_a_time() {
        assert_eq!(parse("2024-02-29"), Some(1_709_164_800 + 43_200));
        assert_eq!(parse("2024-02-29T01:02:03.456Z"), Some(1_709_164_800 + 3723));
        assert_eq!(parse("2024-02-29 01:02:03"), Some(1_709_164_800 + 3723));
        assert_eq!(parse("0000-00-00"), None);
        assert_eq!(parse("1970-01-01"), None, "a zero date is no date");
    }

    #[test]
    fn a_column_settles_its_own_day_and_month_order() {
        assert_eq!(order_of(["3/4/24", "2/29/24"].into_iter()), Order::MonthFirst);
        assert_eq!(order_of(["3/4/24", "29/2/24"].into_iter()), Order::DayFirst);
        assert_eq!(order_of(["03.04.24"].into_iter()), Order::DayFirst);
        assert_eq!(parse_short("2/29/24", Order::MonthFirst), Some(1_709_164_800 + 43_200));
        assert_eq!(parse_short("29/02/2024", Order::DayFirst), Some(1_709_164_800 + 43_200));
    }
}

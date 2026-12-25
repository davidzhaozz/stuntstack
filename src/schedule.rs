//! `rate(...)` and `cron(...)` schedule expressions, in UTC.
use time::{Date, OffsetDateTime, util::days_in_month};

#[derive(Debug, PartialEq)]
pub enum Schedule {
    /// Every this many seconds.
    Rate(i64),
    Cron(Box<Cron>),
}

#[derive(Debug, PartialEq)]
pub struct Cron {
    minutes: u64,
    hours: u64,
    days: Day,
    months: u64,
    weekdays: Weekday,
    /// None means every year.
    years: Option<Vec<(u64, u64, u64)>>,
}

#[derive(Debug, PartialEq)]
enum Day {
    Unset,
    On(u64),
    Last,
    /// The working day closest to this date.
    Nearest(u8),
}

#[derive(Debug, PartialEq)]
enum Weekday {
    Unset,
    On(u64),
    Last(u8),
    Nth(u8, u8),
}

const MONTHS: [&str; 12] = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
const DAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

fn value(s: &str, names: &[&str]) -> Option<u64> {
    names.iter().position(|n| n.eq_ignore_ascii_case(s)).map(|i| i as u64 + 1).or_else(|| s.parse().ok())
}

/// Reads lists, ranges and steps as (from, to, step).
fn ranges(field: &str, low: u64, high: u64, names: &[&str]) -> Option<Vec<(u64, u64, u64)>> {
    field.split(',').map(|part| {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, Some(s.parse::<u64>().ok().filter(|s| *s > 0)?)),
            None => (part, None),
        };
        let (a, b) = match range.split_once('-') {
            _ if range == "*" => (low, high),
            Some((a, b)) => (value(a, names)?, value(b, names)?),
            None => {
                let a = value(range, names)?;
                (a, if step.is_some() { high } else { a })
            }
        };
        (low <= a && a <= high && low <= b && b <= high).then_some((a, b, step.unwrap_or(1)))
    }).collect()
}

fn bits(field: &str, low: u64, high: u64, names: &[&str]) -> Option<u64> {
    let mut out = 0;
    for (a, b, step) in ranges(field, low, high, names)? {
        // A range such as FRI-MON wraps around.
        let end = if a <= b { b } else { b + high - low + 1 };
        for n in (a..=end).step_by(step as usize) {
            out |= 1 << (if n > high { n - (high - low + 1) } else { n });
        }
    }
    Some(out)
}

pub fn parse(s: &str) -> Option<Schedule> {
    if let Some(r) = s.strip_prefix("rate(").and_then(|r| r.strip_suffix(')')) {
        let (n, unit) = r.split_once(' ')?;
        let n: i64 = n.parse().ok().filter(|n| *n > 0)?;
        let seconds = match (unit, n) {
            ("minute", 1) => 60,
            ("hour", 1) => 3600,
            ("day", 1) => 86_400,
            ("minutes", 2..) => 60,
            ("hours", 2..) => 3600,
            ("days", 2..) => 86_400,
            _ => return None,
        };
        return n.checked_mul(seconds).map(Schedule::Rate);
    }
    let c = s.strip_prefix("cron(")?.strip_suffix(')')?;
    let f: Vec<&str> = c.split_whitespace().collect();
    let [min, hour, day, month, weekday, year] = f[..] else { return None };
    let days = match day {
        "?" => Day::Unset,
        "L" => Day::Last,
        d if d.ends_with('W') => Day::Nearest(d[..d.len() - 1].parse().ok().filter(|d| (1..=31).contains(d))?),
        d => Day::On(bits(d, 1, 31, &[])?),
    };
    let one_day = |s: &str| value(s, &DAYS).filter(|d| (1..=7).contains(d)).map(|d| d as u8);
    let weekdays = match weekday {
        "?" => Weekday::Unset,
        "L" => Weekday::On(1 << 7),
        d if d.contains('#') => {
            let (d, n) = d.split_once('#')?;
            Weekday::Nth(one_day(d)?, n.parse().ok().filter(|n| (1..=5).contains(n))?)
        }
        d if d.ends_with('L') => Weekday::Last(one_day(&d[..d.len() - 1])?),
        d => Weekday::On(bits(d, 1, 7, &DAYS)?),
    };
    // Exactly one of the two day fields must be a question mark.
    if (days == Day::Unset) == (weekdays == Weekday::Unset) {
        return None;
    }
    Some(Schedule::Cron(Box::new(Cron {
        minutes: bits(min, 0, 59, &[])?, hours: bits(hour, 0, 23, &[])?, days, months: bits(month, 1, 12, &MONTHS)?, weekdays,
        years: if year == "*" { None } else { Some(ranges(year, 1970, 2199, &[])?) },
    })))
}

impl Cron {
    /// Whether it runs in the minute that contains this time.
    pub fn runs_at(&self, t: OffsetDateTime) -> bool {
        let has = |set: u64, n: u8| set >> n & 1 == 1;
        let (day, last) = (t.day(), days_in_month(t.month(), t.year()));
        let weekday = t.weekday().number_days_from_sunday() + 1;
        let year = t.year() as u64;
        has(self.minutes, t.minute()) && has(self.hours, t.hour()) && has(self.months, t.month() as u8)
            && self.years.as_ref().is_none_or(|y| y.iter().any(|(a, b, s)| (*a..=*b).contains(&year) && (year - a) % s == 0))
            && match self.days {
                Day::Unset => true,
                Day::On(set) => has(set, day),
                Day::Last => day == last,
                Day::Nearest(want) => nearest(t, want.min(last), last) == day,
            }
            && match self.weekdays {
                Weekday::Unset => true,
                Weekday::On(set) => has(set, weekday),
                Weekday::Last(d) => weekday == d && day + 7 > last,
                Weekday::Nth(d, n) => weekday == d && (day - 1) / 7 + 1 == n,
            }
    }
}

fn nearest(t: OffsetDateTime, want: u8, last: u8) -> u8 {
    let Ok(d) = Date::from_calendar_date(t.year(), t.month(), want) else { return 0 };
    match d.weekday() {
        time::Weekday::Saturday => if want == 1 { 3 } else { want - 1 },
        time::Weekday::Sunday => if want == last { want - 2 } else { want + 1 },
        _ => want,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn rates() {
        assert_eq!(parse("rate(5 minutes)"), Some(Schedule::Rate(300)));
        assert_eq!(parse("rate(1 day)"), Some(Schedule::Rate(86_400)));
        for bad in ["rate(1 minutes)", "rate(5 minute)", "rate(0 days)", "rate(5)", "every day", "cron(* * * * *)", "cron(0 0 * * * *)", "cron(60 * * * ? *)", "cron(0 0 ? * ? *)"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
    #[test]
    fn crons() {
        let runs = |s: &str, t| match parse(s) {
            Some(Schedule::Cron(c)) => c.runs_at(t),
            other => panic!("{s}: {other:?}"),
        };
        let friday = datetime!(2026-12-25 10:15:30 UTC);
        for yes in ["cron(15 10 * * ? *)", "cron(0/15 10 ? * MON-FRI *)", "cron(15 10 25 DEC ? 2026)", "cron(* * ? * 6 *)", "cron(15 10 ? * 6L *)", "cron(15 10 ? * FRI#4 *)", "cron(15 8-11 25W * ? 2026-2030)", "cron(15 10 ? * FRI-MON *)"] {
            assert!(runs(yes, friday), "{yes}");
        }
        for no in ["cron(16 10 * * ? *)", "cron(15 10 ? * SAT *)", "cron(15 10 * * ? 2027)", "cron(15 10 L * ? *)", "cron(15 10 ? * FRI#3 *)"] {
            assert!(!runs(no, friday), "{no}");
        }
        assert!(runs("cron(0 0 L * ? *)", datetime!(2028-02-29 0:00 UTC)));
        assert!(runs("cron(0 0 1W * ? *)", datetime!(2026-08-03 0:00 UTC)));
    }
}

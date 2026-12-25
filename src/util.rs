use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use time::OffsetDateTime;

pub fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

pub fn iso(ms: i64) -> String {
    let t = OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.year(), u8::from(t.month()), t.day(), t.hour(), t.minute(), t.second(), t.millisecond()
    )
}

pub fn http_date(ms: i64) -> String {
    httpdate::fmt_http_date(
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms.max(0) as u64),
    )
}

/// Parses an HTTP date to whole seconds since the epoch.
pub fn parse_http_date(s: &str) -> Option<i64> {
    let t = httpdate::parse_http_date(s).ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64)
}

/// Parses SigV4's `20260131T235959Z` to seconds since the epoch.
pub fn parse_amz_date(s: &str) -> Option<i64> {
    if s.len() != 16 || !s.is_ascii() || &s[8..9] != "T" || !s.ends_with('Z') {
        return None;
    }
    let n = |a: usize, b: usize| s[a..b].parse::<u8>().ok();
    let date = time::Date::from_calendar_date(
        s[0..4].parse().ok()?,
        time::Month::try_from(n(4, 6)?).ok()?,
        n(6, 8)?,
    )
    .ok()?;
    let at = time::Time::from_hms(n(9, 11)?, n(11, 13)?, n(13, 15)?).ok()?;
    Some(OffsetDateTime::new_utc(date, at).unix_timestamp())
}

const KEEP: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~').remove(b'/');

pub fn url_encode(s: &str) -> String {
    utf8_percent_encode(s, KEEP).to_string()
}

pub fn url_decode(s: &str) -> Option<String> {
    percent_decode_str(s).decode_utf8().ok().map(|c| c.into_owned())
}

/// Decodes a query string or form body, where `+` means a space.
pub fn parse_form(s: &str) -> Option<Vec<(String, String)>> {
    s.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            Some((url_decode(&k.replace('+', " "))?, url_decode(&v.replace('+', " "))?))
        })
        .collect()
}

/// Encodes one part of a path, where a slash is not a separator.
pub fn url_part(s: &str) -> String {
    url_encode(s).replace('/', "%2F")
}

/// Makes an address usable from here. Inside Docker, "localhost" means the computer running it.
pub fn reach(url: &str, in_container: bool) -> std::result::Result<reqwest::Url, String> {
    let mut u = reqwest::Url::parse(url.trim()).map_err(|_| format!("{url} is not a valid address"))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return Err(format!("{url} must start with http:// or https://"));
    }
    if in_container && matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "0.0.0.0")) {
        u.set_host(Some("host.docker.internal")).map_err(|e| e.to_string())?;
    }
    Ok(u)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dates() {
        assert_eq!(iso(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
        assert_eq!(parse_amz_date("20231114T221320Z"), Some(1_700_000_000));
        assert_eq!(parse_amz_date("garbage"), None);
        assert_eq!(parse_http_date(&http_date(1_700_000_000_000)), Some(1_700_000_000));
    }
    #[test]
    fn forms() {
        assert_eq!(
            parse_form("a=1+2&b=%2B&c").unwrap(),
            vec![("a".into(), "1 2".into()), ("b".into(), "+".into()), ("c".into(), "".into())]
        );
    }
}

//! Minimal ICS parsing and recurrence expansion.
//!
//! Supports FREQ (daily/weekly/monthly/yearly), INTERVAL, COUNT and UNTIL;
//! BYDAY and EXDATE are not expanded. Times without "Z" are server-local.

use chrono::{DateTime, Days, Local, LocalResult, Months, NaiveDate, TimeZone, Utc};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct Event {
    pub title: Option<String>,
    pub start: DateTime<Utc>,
    pub all_day: bool,
    pub rrule: Option<HashMap<String, String>>,
}

/// Parse 20261113, 20261113T090000 (local) or 20261113T090000Z (UTC).
pub fn parse_date(value: &str) -> Option<(DateTime<Utc>, bool)> {
    let b = value.as_bytes();
    let (day, time) = match b.len() {
        8 => (value, None),
        15 | 16 if b[8] == b'T' => (&value[..8], Some(&value[9..])),
        _ => return None,
    };
    if !day.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(
        day[..4].parse().ok()?,
        day[4..6].parse().ok()?,
        day[6..8].parse().ok()?,
    )?;
    let Some(time) = time else {
        return Some((to_utc(date.and_hms_opt(0, 0, 0)?, false)?, true));
    };
    let (digits, utc) = match time.strip_suffix('Z') {
        Some(d) => (d, true),
        None => (time, false),
    };
    if digits.len() != 6 || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let dt = date.and_hms_opt(
        digits[..2].parse().ok()?,
        digits[2..4].parse().ok()?,
        digits[4..].parse().ok()?,
    )?;
    Some((to_utc(dt, utc)?, false))
}

fn to_utc(dt: chrono::NaiveDateTime, utc: bool) -> Option<DateTime<Utc>> {
    if utc {
        return Some(dt.and_utc());
    }
    match Local.from_local_datetime(&dt) {
        LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => Some(t.with_timezone(&Utc)),
        LocalResult::None => None,
    }
}

fn unescape(value: &str) -> String {
    let mut out = String::new();
    let value = value.replace("\\n", " ");
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some(',' | ';' | '\\')) {
            out.push(chars.next().unwrap());
        } else {
            out.push(c);
        }
    }
    out
}

pub fn parse_ics(text: &str) -> Vec<Event> {
    // Unfold continued lines (CRLF or LF followed by space/tab).
    let mut unfolded = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let crlf = c == '\r' && chars.peek() == Some(&'\n');
        if crlf || c == '\n' {
            let mut rest = chars.clone();
            if crlf {
                rest.next();
            }
            if matches!(rest.peek(), Some(' ' | '\t')) {
                chars = rest;
                chars.next();
                continue;
            }
        }
        unfolded.push(c);
    }

    struct Partial {
        title: Option<String>,
        start: Option<(DateTime<Utc>, bool)>,
        rrule: Option<HashMap<String, String>>,
    }
    let mut events = Vec::new();
    let mut cur: Option<Partial> = None;
    for line in unfolded.lines() {
        if line == "BEGIN:VEVENT" {
            cur = Some(Partial {
                title: None,
                start: None,
                rrule: None,
            });
        } else if line == "END:VEVENT" {
            if let Some(Partial {
                title,
                start: Some((start, all_day)),
                rrule,
            }) = cur.take()
            {
                events.push(Event {
                    title,
                    start,
                    all_day,
                    rrule,
                });
            }
        } else if let Some(ev) = cur.as_mut() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key.split(';').next().unwrap_or("") {
                "SUMMARY" => ev.title = Some(unescape(value)),
                "DTSTART" => ev.start = parse_date(value),
                "RRULE" => {
                    ev.rrule = Some(
                        value
                            .split(';')
                            .filter_map(|p| p.split_once('='))
                            .map(|(k, v)| (k.to_owned(), v.to_owned()))
                            .collect(),
                    )
                }
                _ => {}
            }
        }
    }
    events
}

/// Occurrences of `ev` within [from, to].
pub fn occurrences(ev: &Event, from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<DateTime<Utc>> {
    let Some(rule) = &ev.rrule else {
        return if ev.start >= from && ev.start <= to {
            vec![ev.start]
        } else {
            vec![]
        };
    };
    let (months, days) = match rule.get("FREQ").map(String::as_str) {
        Some("DAILY") => (0, 1),
        Some("WEEKLY") => (0, 7),
        Some("MONTHLY") => (1, 0),
        Some("YEARLY") => (12, 0),
        _ => return vec![],
    };
    let interval: u32 = rule
        .get("INTERVAL")
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1);
    let count: u32 = rule
        .get("COUNT")
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(u32::MAX);
    let until = rule.get("UNTIL").and_then(|v| parse_date(v)).map(|d| d.0);
    let start = ev.start.with_timezone(&Local);
    let mut out = Vec::new();
    for n in 0..count.min(5000) {
        let step = n.saturating_mul(interval);
        let Some(d) = start
            .checked_add_months(Months::new(months * step))
            .and_then(|d| d.checked_add_days(Days::new(u64::from(days * step))))
        else {
            break;
        };
        let d = d.with_timezone(&Utc);
        if d > to || until.is_some_and(|u| d > u) {
            break;
        }
        if d >= from {
            out.push(d);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dates() {
        assert_eq!(
            parse_date("20261113T090000Z").unwrap().0.to_rfc3339(),
            "2026-11-13T09:00:00+00:00"
        );
        assert!(parse_date("20261113").unwrap().1);
        assert!(parse_date("2026-11-13").is_none());
        assert!(parse_date("20261301").is_none());
    }

    #[test]
    fn parses_folded_and_escaped_events() {
        let ics = "BEGIN:VEVENT\r\nSUMMARY:Lunch\\, with\r\n  Bob\r\nDTSTART:20261113T090000Z\r\nRRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nSUMMARY:No start\r\nEND:VEVENT\r\n";
        let evs = parse_ics(ics);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].title.as_deref(), Some("Lunch, with Bob"));
        let from = "2026-11-01T00:00:00Z".parse().unwrap();
        let to = "2026-12-31T00:00:00Z".parse().unwrap();
        assert_eq!(occurrences(&evs[0], from, to).len(), 3);
    }

    #[test]
    fn until_and_interval() {
        let ics = "BEGIN:VEVENT\nDTSTART:20261101T100000Z\nRRULE:FREQ=WEEKLY;INTERVAL=2;UNTIL=20261201T000000Z\nEND:VEVENT\n";
        let ev = &parse_ics(ics)[0];
        let from = "2026-11-01T00:00:00Z".parse().unwrap();
        let to = "2027-01-01T00:00:00Z".parse().unwrap();
        assert_eq!(occurrences(ev, from, to).len(), 3); // 1st, 15th, 29th
    }
}

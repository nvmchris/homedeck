//! Minimal ICS parsing and recurrence expansion.
//!
//! Supported: FREQ (daily/weekly/monthly/yearly), INTERVAL, COUNT, UNTIL, WKST,
//! BYDAY (daily, weekly, and monthly with ordinals like 2MO or -1FR), EXDATE,
//! RECURRENCE-ID (moved and cancelled instances), STATUS:CANCELLED and TZID
//! (IANA names, read from the system zoneinfo). Times without "Z" or with an
//! unknown TZID are server-local.
//!
//! An event is found while it overlaps the range, using DTEND (exclusive) or
//! DURATION. All-day events and the weeks and days of a DURATION count calendar
//! days, so they keep them across daylight saving switches. A missing, invalid or
//! negative end means only the start counts (all-day events: one day).
//!
//! Not supported:
//! - BYMONTHDAY, BYMONTH, BYSETPOS, BYYEARDAY, BYWEEKNO, BYHOUR, BYMINUTE,
//!   BYSECOND and yearly BYDAY: such rules repeat on DTSTART's date only
//! - sub-daily FREQ (not shown), RDATE, RECURRENCE-ID with RANGE=THISANDFUTURE
//! - VTIMEZONE definitions and non-IANA (e.g. Windows) zone names
//!
//! Monthly/yearly rules without BYDAY move a missing day (31st, 29 February) to
//! the end of the month, although RFC 5545 would skip it.
//!
//! Feeds are untrusted: events, expansion work, zones, title length and event
//! length (100 years) are capped.

use chrono::{
    DateTime, Datelike, Days, Local, Months, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Utc,
    Weekday,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

const MAX_EVENTS: usize = 20_000;
const MAX_TITLE_CHARS: usize = 500;
const MAX_ZONES: usize = 64;
/// Periods and instances examined per recurring event.
const MAX_PER_EVENT: u32 = 5000;
/// The same, summed over all events of one feed.
// shortcut: later events of a pathological feed are cut off silently, log it if that ever happens.
pub const FEED_BUDGET: u32 = 2_000_000;
/// Longest event, about 100 years. Longer ones are cut to this.
const MAX_LENGTH_DAYS: u64 = 36_525;

#[derive(Debug, Clone)]
enum Zone {
    Utc,
    Local,
    Named(Arc<tz::TimeZone>),
}

impl Zone {
    /// Wall-clock time to UTC. Ambiguous times take the earlier instant; skipped
    /// ones use the offset from before the gap (RFC 5545, 3.3.5).
    fn to_utc(&self, t: NaiveDateTime) -> Option<DateTime<Utc>> {
        match self {
            Zone::Utc => Some(t.and_utc()),
            Zone::Local => {
                let at = |t: NaiveDateTime| Local.from_local_datetime(&t).earliest();
                match at(t) {
                    Some(d) => Some(d.with_timezone(&Utc)),
                    None => {
                        let before = at(t.checked_sub_days(Days::new(1))?)?;
                        let offset = before.offset().local_minus_utc();
                        t.and_utc()
                            .checked_sub_signed(TimeDelta::seconds(offset.into()))
                    }
                }
            }
            Zone::Named(zone) => {
                use chrono::Timelike;
                let found = tz::DateTime::find(
                    t.year(),
                    t.month() as u8,
                    t.day() as u8,
                    t.hour() as u8,
                    t.minute() as u8,
                    t.second() as u8,
                    0,
                    zone.as_ref().as_ref(),
                )
                .ok()?;
                match found.into_inner().first()? {
                    tz::datetime::FoundDateTimeKind::Normal(d) => {
                        DateTime::from_timestamp(d.unix_time(), 0)
                    }
                    tz::datetime::FoundDateTimeKind::Skipped {
                        before_transition, ..
                    } => {
                        let offset = before_transition.local_time_type().ut_offset();
                        DateTime::from_timestamp(t.and_utc().timestamp() - i64::from(offset), 0)
                    }
                }
            }
        }
    }
}

/// Zones by TZID, each loaded once per feed.
#[derive(Default)]
struct Zones(HashMap<String, Zone>);

impl Zones {
    fn get(&mut self, id: &str) -> Zone {
        if let Some(zone) = self.0.get(id) {
            return zone.clone();
        }
        // The id names a file below the zoneinfo directory: no absolute or parent paths.
        let safe = !id.starts_with('/')
            && id.len() <= 64
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/_+-".contains(&c));
        if !safe || self.0.len() >= MAX_ZONES {
            return Zone::Local;
        }
        let zone =
            tz::TimeZone::from_posix_tz(id).map_or(Zone::Local, |z| Zone::Named(Arc::new(z)));
        self.0.insert(id.to_owned(), zone.clone());
        zone
    }
}

/// A DATE or DATE-TIME value.
#[derive(Debug, Clone)]
struct Time {
    wall: NaiveDateTime,
    zone: Zone,
    all_day: bool,
    utc: DateTime<Utc>,
}

/// How long an event lasts: calendar days on its own clock, then exact time.
#[derive(Debug, Clone, Copy, Default)]
struct Length {
    days: u64,
    time: TimeDelta,
}

impl Length {
    fn new(days: u64, seconds: u64) -> Length {
        let max_seconds = MAX_LENGTH_DAYS * 86_400;
        Length {
            days: days.min(MAX_LENGTH_DAYS),
            time: TimeDelta::seconds(seconds.min(max_seconds) as i64),
        }
    }

    /// The length given by DTEND or else DURATION, ignoring unusable values.
    fn of(start: &Time, end: Option<Time>, duration: Option<Length>) -> Length {
        let from_end = end
            .filter(|end| end.all_day == start.all_day)
            .and_then(|end| {
                let length = if start.all_day {
                    let days = (end.wall.date() - start.wall.date()).num_days();
                    Length::new(u64::try_from(days).ok()?, 0)
                } else {
                    let seconds = (end.utc - start.utc).num_seconds();
                    Length::new(0, u64::try_from(seconds).ok()?)
                };
                (!length.is_zero()).then_some(length)
            });
        // All-day events only take whole days, and last one without a usable end.
        let duration = duration.filter(|d| !start.all_day || (d.days > 0 && d.time.is_zero()));
        from_end.or(duration).unwrap_or(Length {
            days: start.all_day.into(),
            ..Length::default()
        })
    }

    fn is_zero(&self) -> bool {
        self.days == 0 && self.time.is_zero()
    }
}

/// Parse a non-negative DURATION such as P2W, P1DT12H or PT30M.
fn parse_duration(value: &str) -> Option<Length> {
    let value = value.strip_prefix('+').unwrap_or(value).strip_prefix('P')?;
    let (date, time) = match value.split_once('T') {
        Some((date, time)) => (date, Some(time)),
        None => (value, None),
    };
    let number = |digits: &str| {
        digits
            .bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| digits.parse::<u64>().ok())
            .flatten()
    };
    let days = if date.is_empty() {
        time?;
        0
    } else if let Some(weeks) = date.strip_suffix('W') {
        if time.is_some() {
            return None;
        }
        number(weeks)?.saturating_mul(7)
    } else {
        number(date.strip_suffix('D')?)?
    };
    let mut seconds = 0u64;
    if let Some(mut rest) = time {
        if rest.is_empty() {
            return None;
        }
        for (unit, size) in [('H', 3600), ('M', 60), ('S', 1)] {
            if let Some((digits, tail)) = rest.split_once(unit) {
                seconds = seconds.saturating_add(number(digits)?.saturating_mul(size));
                rest = tail;
            }
        }
        if !rest.is_empty() {
            return None;
        }
    }
    Some(Length::new(days, seconds))
}

#[derive(Debug, Clone)]
pub struct Event {
    pub title: Option<String>,
    pub all_day: bool,
    start: Time,
    length: Length,
    rrule: Option<HashMap<String, String>>,
    /// Instances removed by EXDATE or replaced by a RECURRENCE-ID event.
    skip: HashSet<DateTime<Utc>>,
    skip_days: HashSet<NaiveDate>,
}

/// Parse 20261113, 20261113T090000 (in `zone`) or 20261113T090000Z (UTC).
fn parse_time(value: &str, zone: Zone) -> Option<Time> {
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
    let make = |wall, zone: Zone, all_day| {
        Some(Time {
            wall,
            utc: zone.to_utc(wall)?,
            zone,
            all_day,
        })
    };
    let Some(time) = time else {
        return make(date.and_hms_opt(0, 0, 0)?, Zone::Local, true);
    };
    let (digits, zone) = match time.strip_suffix('Z') {
        Some(d) => (d, Zone::Utc),
        None => (time, zone),
    };
    if digits.len() != 6 || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let wall = date.and_hms_opt(
        digits[..2].parse().ok()?,
        digits[2..4].parse().ok()?,
        digits[4..].parse().ok()?,
    )?;
    make(wall, zone, false)
}

/// Split "NAME;PARAMS:VALUE" at the first colon outside quotes.
fn split_line(line: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    let colon = line.bytes().position(|c| {
        quoted ^= c == b'"';
        c == b':' && !quoted
    })?;
    Some((&line[..colon], &line[colon + 1..]))
}

fn tzid(params: &str) -> Option<&str> {
    params
        .split(';')
        .find_map(|p| p.strip_prefix("TZID="))
        .map(|v| v.trim_matches('"'))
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

    #[derive(Default)]
    struct Partial {
        uid: Option<String>,
        title: Option<String>,
        start: Option<Time>,
        end: Option<Time>,
        duration: Option<Length>,
        rrule: Option<HashMap<String, String>>,
        skip: HashSet<DateTime<Utc>>,
        skip_days: HashSet<NaiveDate>,
        recurrence_id: Option<Time>,
        cancelled: bool,
    }
    let mut zones = Zones::default();
    let mut events: Vec<(Option<String>, Event)> = Vec::new();
    // UID -> instances that have their own VEVENT.
    let mut replaced: HashMap<String, Vec<Time>> = HashMap::new();
    let mut cur: Option<Partial> = None;
    // Depth of components inside the event (VALARM has its own UID and SUMMARY).
    let mut nested = 0u32;
    for line in unfolded.lines() {
        if line == "BEGIN:VEVENT" {
            cur = Some(Partial::default());
            nested = 0;
        } else if line == "END:VEVENT" {
            let Some(ev) = cur.take() else {
                continue;
            };
            let master = ev.recurrence_id.is_none();
            if let (Some(uid), Some(id)) = (&ev.uid, ev.recurrence_id) {
                replaced.entry(uid.clone()).or_default().push(id);
            }
            let Some(start) = ev.start else {
                continue;
            };
            if ev.cancelled || events.len() >= MAX_EVENTS {
                continue;
            }
            let event = Event {
                title: ev.title,
                all_day: start.all_day,
                length: Length::of(&start, ev.end, ev.duration),
                start,
                rrule: ev.rrule.filter(|_| master),
                skip: ev.skip,
                skip_days: ev.skip_days,
            };
            events.push((ev.uid.filter(|_| master), event));
        } else if line.starts_with("BEGIN:") {
            nested = nested.saturating_add(1);
        } else if line.starts_with("END:") {
            nested = nested.saturating_sub(1);
        } else if let Some(ev) = cur.as_mut().filter(|_| nested == 0) {
            let Some((key, value)) = split_line(line) else {
                continue;
            };
            let (name, params) = key.split_once(';').unwrap_or((key, ""));
            let mut time = |v: &str| {
                let zone = tzid(params).map_or(Zone::Local, |id| zones.get(id));
                parse_time(v, zone)
            };
            match name {
                "UID" => ev.uid = Some(value.to_owned()),
                "SUMMARY" => {
                    ev.title = Some(unescape(value).chars().take(MAX_TITLE_CHARS).collect())
                }
                "DTSTART" => ev.start = time(value),
                "DTEND" => ev.end = time(value),
                "DURATION" => ev.duration = parse_duration(value),
                "RECURRENCE-ID" => ev.recurrence_id = time(value),
                "STATUS" => ev.cancelled = value == "CANCELLED",
                "EXDATE" => {
                    for t in value.split(',').filter_map(&mut time) {
                        if t.all_day {
                            ev.skip_days.insert(t.wall.date());
                        } else {
                            ev.skip.insert(t.utc);
                        }
                    }
                }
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
        .into_iter()
        .map(|(uid, mut ev)| {
            // `uid` is only kept for masters, so overrides never skip themselves.
            for t in uid.and_then(|u| replaced.remove(&u)).into_iter().flatten() {
                if t.all_day {
                    ev.skip_days.insert(t.wall.date());
                } else {
                    ev.skip.insert(t.utc);
                }
            }
            ev
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

/// A BYDAY entry: ordinal within the month (0 = every) and weekday.
type ByDay = (i8, Weekday);

fn weekday(code: &str) -> Option<Weekday> {
    Some(match code {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    })
}

/// The BYDAY list, or empty if the rule needs something we don't support.
fn by_day(rule: &HashMap<String, String>, freq: Freq) -> Vec<ByDay> {
    const UNSUPPORTED: [&str; 8] = [
        "BYMONTHDAY",
        "BYMONTH",
        "BYSETPOS",
        "BYYEARDAY",
        "BYWEEKNO",
        "BYHOUR",
        "BYMINUTE",
        "BYSECOND",
    ];
    let Some(list) = rule.get("BYDAY") else {
        return vec![];
    };
    if freq == Freq::Yearly || UNSUPPORTED.iter().any(|k| rule.contains_key(*k)) {
        return vec![];
    }
    let mut out = Vec::new();
    for item in list.split(',') {
        let Some((ordinal, code)) = item
            .len()
            .checked_sub(2)
            .and_then(|i| item.split_at_checked(i))
        else {
            return vec![];
        };
        let ordinal: Option<i8> = match ordinal {
            "" => Some(0),
            n if freq == Freq::Monthly => {
                n.parse().ok().filter(|n| (-5..=5).contains(n) && *n != 0)
            }
            _ => None,
        };
        let (Some(ordinal), Some(day)) = (ordinal, weekday(code)) else {
            return vec![];
        };
        if !out.contains(&(ordinal, day)) {
            out.push((ordinal, day));
        }
    }
    out
}

fn matches_day(by_day: &[ByDay], d: NaiveDate) -> bool {
    let nth = (d.day0() / 7 + 1) as i8;
    let from_end = -(((u32::from(d.num_days_in_month()) - d.day()) / 7 + 1) as i8);
    by_day
        .iter()
        .any(|&(n, day)| day == d.weekday() && (n == 0 || n == nth || n == from_end))
}

/// Candidate dates of the `step`-th frequency unit after `start`, in order.
/// None once the calendar runs out.
fn period(
    freq: Freq,
    by_day: &[ByDay],
    wkst: Weekday,
    start: NaiveDate,
    step: u32,
) -> Option<Vec<NaiveDate>> {
    let (first, len) = match freq {
        Freq::Daily => (start.checked_add_days(Days::new(step.into()))?, 1),
        Freq::Weekly => {
            let day = start.checked_add_days(Days::new(u64::from(step) * 7))?;
            if by_day.is_empty() {
                (day, 1)
            } else {
                let into_week = day.weekday().days_since(wkst);
                (day.checked_sub_days(Days::new(into_week.into()))?, 7)
            }
        }
        Freq::Monthly if !by_day.is_empty() => {
            let first = start.with_day(1)?.checked_add_months(Months::new(step))?;
            (first, first.num_days_in_month())
        }
        Freq::Monthly => (start.checked_add_months(Months::new(step))?, 1),
        Freq::Yearly => (
            start.checked_add_months(Months::new(step.checked_mul(12)?))?,
            1,
        ),
    };
    Some(
        first
            .iter_days()
            .take(len.into())
            .filter(|&d| by_day.is_empty() || matches_day(by_day, d))
            .collect(),
    )
}

/// Starts of the occurrences of `ev` that begin by `to` and either begin at or
/// after `from` or are still running then. `budget` limits the work over many events.
pub fn occurrences(
    ev: &Event,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    budget: &mut u32,
) -> Vec<DateTime<Utc>> {
    let start = &ev.start;
    let first_day = start.wall.date();
    let Length { days: whole, time } = ev.length;
    let runs_at_from = |day: NaiveDate| {
        day.checked_add_days(Days::new(whole))
            .and_then(|last| start.zone.to_utc(last.and_time(start.wall.time())))
            .and_then(|end| end.checked_add_signed(time))
            .is_some_and(|end| end > from)
    };
    let shown = |day: NaiveDate, at: DateTime<Utc>| {
        at <= to
            && (at >= from || runs_at_from(day))
            && !ev.skip.contains(&at)
            && !ev.skip_days.contains(&day)
    };
    let Some(rule) = &ev.rrule else {
        return if shown(first_day, start.utc) {
            vec![start.utc]
        } else {
            vec![]
        };
    };
    let freq = match rule.get("FREQ").map(String::as_str) {
        Some("DAILY") => Freq::Daily,
        Some("WEEKLY") => Freq::Weekly,
        Some("MONTHLY") => Freq::Monthly,
        Some("YEARLY") => Freq::Yearly,
        _ => return vec![],
    };
    let positive = |key: &str| {
        rule.get(key)
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&n| n > 0)
    };
    let interval = positive("INTERVAL").unwrap_or(1);
    let count = positive("COUNT").unwrap_or(u32::MAX).min(MAX_PER_EVENT);
    let until = rule
        .get("UNTIL")
        .and_then(|v| parse_time(v, start.zone.clone()))
        .map(|t| t.utc);
    let wkst = rule
        .get("WKST")
        .and_then(|v| weekday(v))
        .unwrap_or(Weekday::Mon);
    let by_day = by_day(rule, freq);
    // Days well before the window (and UNTIL) are only counted, not converted to UTC.
    // Instances starting up to one event length before the window may still run.
    let length_days = TimeDelta::days(whole as i64 + time.num_days() + 1);
    let earliest = from
        .checked_sub_signed(length_days)
        .unwrap_or(DateTime::<Utc>::MIN_UTC);
    let near = until.map_or(earliest, |u| u.min(earliest)).date_naive();
    let near = near.checked_sub_days(Days::new(2)).unwrap_or(near);

    let mut out = Vec::new();
    let mut seen = 0;
    // DTSTART is always the first instance, even if BYDAY does not match it.
    let mut days = vec![first_day];
    for n in 0..MAX_PER_EVENT {
        let Some(found) = n
            .checked_mul(interval)
            .and_then(|step| period(freq, &by_day, wkst, first_day, step))
        else {
            break;
        };
        days.extend(found.into_iter().filter(|&d| d > first_day));
        for day in days.drain(..) {
            if seen >= count || *budget == 0 {
                return out;
            }
            seen += 1;
            *budget -= 1;
            if day < near {
                continue;
            }
            let Some(at) = start.zone.to_utc(day.and_time(start.wall.time())) else {
                continue;
            };
            if at > to || until.is_some_and(|u| at > u) {
                return out;
            }
            if shown(day, at) {
                out.push(at);
            }
        }
        // Periods without any match still cost work.
        *budget = budget.saturating_sub(1);
        if *budget == 0 {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(lines: &str) -> String {
        format!("BEGIN:VEVENT\n{lines}\nEND:VEVENT\n")
    }

    /// All starts in [from, to] as "2026-03-02T09:00", sorted.
    fn between(ics: &str, from: &str, to: &str) -> Vec<String> {
        let at = |d: &str| format!("{d}T00:00:00Z").parse().unwrap();
        let mut budget = FEED_BUDGET;
        let mut all: Vec<_> = parse_ics(ics)
            .iter()
            .flat_map(|ev| occurrences(ev, at(from), at(to), &mut budget))
            .collect();
        all.sort();
        all.iter()
            .map(|d| d.format("%Y-%m-%dT%H:%M").to_string())
            .collect()
    }

    fn days(ics: &str) -> Vec<String> {
        between(ics, "2026-01-01", "2027-01-01")
            .iter()
            .map(|d| d[5..10].to_owned())
            .collect()
    }

    fn rule(start: &str, rrule: &str) -> Vec<String> {
        days(&event(&format!("DTSTART:{start}T090000Z\nRRULE:{rrule}")))
    }

    #[test]
    fn parses_dates() {
        let parse = |v| parse_time(v, Zone::Utc);
        assert_eq!(
            parse("20261113T090000Z").unwrap().utc.to_rfc3339(),
            "2026-11-13T09:00:00+00:00"
        );
        assert!(parse("20261113").unwrap().all_day);
        assert!(parse("2026-11-13").is_none());
        assert!(parse("20261301").is_none());
    }

    #[test]
    fn parses_folded_and_escaped_events() {
        let ics = "BEGIN:VEVENT\r\nSUMMARY:Lunch\\, with\r\n  Bob\r\nDTSTART:20261113T090000Z\r\nRRULE:FREQ=DAILY;COUNT=3\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nSUMMARY:No start\r\nEND:VEVENT\r\n";
        let evs = parse_ics(ics);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].title.as_deref(), Some("Lunch, with Bob"));
        assert_eq!(days(ics), ["11-13", "11-14", "11-15"]);
    }

    #[test]
    fn until_and_interval() {
        assert_eq!(
            rule("20261101", "FREQ=WEEKLY;INTERVAL=2;UNTIL=20261201T000000Z"),
            ["11-01", "11-15", "11-29"]
        );
    }

    #[test]
    fn weekly_by_day_with_count_and_until() {
        // 2026-03-02 is a Monday.
        assert_eq!(
            rule("20260302", "FREQ=WEEKLY;BYDAY=MO,WE,FR;COUNT=5"),
            ["03-02", "03-04", "03-06", "03-09", "03-11"]
        );
        assert_eq!(
            rule("20260304", "FREQ=WEEKLY;BYDAY=MO,WE;UNTIL=20260311T090000Z"),
            ["03-04", "03-09", "03-11"]
        );
        assert_eq!(
            rule("20260302", "FREQ=DAILY;BYDAY=MO,TU;COUNT=4"),
            ["03-02", "03-03", "03-09", "03-10"]
        );
    }

    #[test]
    fn week_start_changes_interval_weeks() {
        // The example from RFC 5545: 5 August 1997 was a Tuesday.
        let run = |wkst| {
            let rrule = format!("FREQ=WEEKLY;INTERVAL=2;COUNT=4;BYDAY=TU,SU;WKST={wkst}");
            let ics = event(&format!("DTSTART:19970805T090000Z\nRRULE:{rrule}"));
            between(&ics, "1997-08-01", "1997-10-01")
                .iter()
                .map(|d| d[8..10].to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(run("MO"), ["05", "10", "19", "24"]);
        assert_eq!(run("SU"), ["05", "17", "19", "31"]);
    }

    #[test]
    fn monthly_by_day() {
        assert_eq!(
            rule("20260309", "FREQ=MONTHLY;BYDAY=2MO;COUNT=3"),
            ["03-09", "04-13", "05-11"]
        );
        assert_eq!(
            rule("20260130", "FREQ=MONTHLY;BYDAY=-1FR;INTERVAL=2;COUNT=3"),
            ["01-30", "03-27", "05-29"]
        );
    }

    #[test]
    fn unsupported_parts_repeat_on_the_start_date() {
        for rrule in [
            "FREQ=MONTHLY;BYDAY=MO,TU;BYSETPOS=-1;COUNT=2",
            "FREQ=MONTHLY;BYDAY=XX;COUNT=2",
            "FREQ=MONTHLY;BYDAY=é;COUNT=2",
        ] {
            assert_eq!(rule("20260309", rrule), ["03-09", "04-09"], "{rrule}");
        }
        // As before: a missing day moves to the end of the month.
        assert_eq!(
            rule("20260131", "FREQ=MONTHLY;COUNT=3"),
            ["01-31", "02-28", "03-31"]
        );
    }

    #[test]
    fn daylight_saving_and_time_zones() {
        // Europe/Berlin switches on 2026-03-29: 02:30 does not exist that day.
        let ics = event("DTSTART;TZID=Europe/Berlin:20260328T023000\nRRULE:FREQ=DAILY;COUNT=3");
        assert_eq!(
            between(&ics, "2026-03-01", "2026-04-01"),
            ["2026-03-28T01:30", "2026-03-29T01:30", "2026-03-30T00:30"]
        );
        let ics =
            event("DTSTART;TZID=\"America/New_York\":20261031T090000\nRRULE:FREQ=DAILY;COUNT=2");
        assert_eq!(
            between(&ics, "2026-10-01", "2026-12-01"),
            ["2026-10-31T13:00", "2026-11-01T14:00"]
        );
    }

    #[test]
    fn unknown_or_unsafe_zone_is_local() {
        let local = days(&event("DTSTART:20260302T120000"));
        for id in [
            "W. Europe Standard Time",
            "\"(UTC+01:00) Berlin\"",
            "/etc/passwd",
            "../../etc/passwd",
            "No/Where",
        ] {
            let ics = event(&format!("DTSTART;TZID={id}:20260302T120000"));
            assert_eq!(days(&ics), local, "{id}");
            assert!(matches!(parse_ics(&ics)[0].start.zone, Zone::Local), "{id}");
        }
    }

    #[test]
    fn excluded_dates() {
        let ics = event(
            "DTSTART;TZID=Europe/Berlin:20260302T090000\nRRULE:FREQ=DAILY;COUNT=5\n\
             EXDATE;TZID=Europe/Berlin:20260303T090000,20260304T090000\n\
             EXDATE;VALUE=DATE:20260305",
        );
        // Excluded instances still count towards COUNT.
        assert_eq!(days(&ics), ["03-02", "03-06"]);
        let all_day = event(
            "DTSTART;VALUE=DATE:20260302\nRRULE:FREQ=WEEKLY;COUNT=3\nEXDATE;VALUE=DATE:20260309",
        );
        let found = parse_ics(&all_day);
        assert!(found[0].all_day);
        let from = "2026-03-01T00:00:00Z".parse().unwrap();
        let to = "2026-04-01T00:00:00Z".parse().unwrap();
        assert_eq!(occurrences(&found[0], from, to, &mut 100).len(), 2);
    }

    #[test]
    fn moved_and_cancelled_instances() {
        let master = event(
            "UID:a\nDTSTART:20260302T090000Z\nRRULE:FREQ=DAILY;COUNT=4\n\
             BEGIN:VALARM\nUID:alarm\nEND:VALARM",
        );
        let moved = event("UID:a\nRECURRENCE-ID:20260303T090000Z\nDTSTART:20260310T090000Z");
        let cancelled = event(
            "UID:a\nRECURRENCE-ID:20260304T090000Z\nDTSTART:20260304T090000Z\nSTATUS:CANCELLED",
        );
        // The order in the feed does not matter.
        let ics = format!("{moved}{master}{cancelled}");
        assert_eq!(days(&ics), ["03-02", "03-05", "03-10"]);
        let gone = event("DTSTART:20260302T090000Z\nSTATUS:CANCELLED");
        assert!(days(&gone).is_empty());
    }

    #[test]
    fn hostile_rules_are_bounded() {
        for rrule in [
            "FREQ=DAILY;INTERVAL=4294967295",
            "FREQ=YEARLY;INTERVAL=4294967295",
            "FREQ=DAILY;INTERVAL=7;BYDAY=TU",
            "FREQ=MONTHLY;BYDAY=5MO;INTERVAL=4000000000",
            "FREQ=WEEKLY;COUNT=99999999999;UNTIL=garbage",
        ] {
            rule("20260302", rrule);
        }
        let ics = event("DTSTART:00010101T000000Z\nRRULE:FREQ=DAILY").repeat(3);
        let from = "2026-01-01T00:00:00Z".parse().unwrap();
        let to = "9999-01-01T00:00:00Z".parse().unwrap();
        let mut budget = 100;
        for ev in parse_ics(&ics) {
            assert!(occurrences(&ev, from, to, &mut budget).is_empty());
        }
        assert_eq!(budget, 0);
        let long = event(&format!("SUMMARY:{}\nDTSTART:20260101", "x".repeat(10_000)));
        assert_eq!(parse_ics(&long)[0].title.as_ref().unwrap().len(), 500);
    }

    /// Starts of what a range beginning at local midnight of `from` shows, as local "MM-DD".
    fn running(ics: &str, from: &str) -> Vec<String> {
        let midnight = |d: NaiveDate| Zone::Local.to_utc(d.and_hms_opt(0, 0, 0).unwrap());
        let day: NaiveDate = from.parse().unwrap();
        let from = midnight(day).unwrap();
        let to = midnight(day + Days::new(14)).unwrap();
        let mut budget = FEED_BUDGET;
        let mut all: Vec<_> = parse_ics(ics)
            .iter()
            .flat_map(|ev| occurrences(ev, from, to, &mut budget))
            .collect();
        all.sort();
        all.iter()
            .map(|d| d.with_timezone(&Local).format("%m-%d").to_string())
            .collect()
    }

    /// Whether an event with these lines is shown in a range starting 2026-03-10 UTC.
    fn still_shown(lines: &str) -> bool {
        !between(&event(lines), "2026-03-10", "2026-03-24").is_empty()
    }

    #[test]
    fn running_events_stay_until_they_end() {
        let start = "DTSTART:20260308T220000Z";
        for (end, expected) in [
            ("DTEND:20260310T000001Z", true),
            ("DTEND:20260310T000000Z", false),
            ("DTEND;TZID=Europe/Berlin:20260310T020000", true),
            ("DURATION:P1DT2H1S", true),
            ("DURATION:P1DT2H", false),
            ("DURATION:+PT26H1M", true),
            ("DURATION:PT93601S", true),
            ("DURATION:P1W", true),
        ] {
            assert_eq!(still_shown(&format!("{start}\n{end}")), expected, "{end}");
            // The order of the properties does not matter.
            assert_eq!(still_shown(&format!("{end}\n{start}")), expected, "{end}");
        }
    }

    #[test]
    fn unusable_ends_are_ignored() {
        for end in [
            "",
            "DTEND:garbage",
            "DTEND:20260301T000000Z",
            "DTEND;VALUE=DATE:20260320",
            "DURATION:-P30D",
            "DURATION:P",
            "DURATION:PT",
            "DURATION:P30",
            "DURATION:P1DT",
            "DURATION:P1W2D",
            "DURATION:PT1S1H",
            "DURATION:P1H",
            "DURATION:P30Dé",
            "DURATION:P99999999999999999999999D",
        ] {
            assert!(
                !still_shown(&format!("DTSTART:20260308T220000Z\n{end}")),
                "{end}"
            );
            // It still shows when it starts inside the range.
            assert!(
                still_shown(&format!("DTSTART:20260311T220000Z\n{end}")),
                "{end}"
            );
        }
    }

    #[test]
    fn all_day_end_is_exclusive() {
        let ics = event("DTSTART;VALUE=DATE:20260308\nDTEND;VALUE=DATE:20260311");
        assert_eq!(running(&ics, "2026-03-10"), ["03-08"]);
        assert!(running(&ics, "2026-03-11").is_empty());
        let ics = event("DTSTART;VALUE=DATE:20260308\nDURATION:P3D");
        assert_eq!(running(&ics, "2026-03-10"), ["03-08"]);
        assert!(running(&ics, "2026-03-11").is_empty());
        for end in ["", "DTEND;VALUE=DATE:20260308", "DURATION:PT72H"] {
            let ics = event(&format!("DTSTART;VALUE=DATE:20260308\n{end}"));
            assert_eq!(running(&ics, "2026-03-08"), ["03-08"], "{end}");
            assert!(running(&ics, "2026-03-09").is_empty(), "{end}");
        }
    }

    #[test]
    fn length_across_daylight_saving() {
        // All-day events keep their calendar days (run with TZ=Europe/Berlin to see the switch).
        for day in ["20260329", "20261025"] {
            let ics = event(&format!("DTSTART;VALUE=DATE:{day}\nDURATION:P1D"));
            let date = NaiveDate::parse_from_str(day, "%Y%m%d").unwrap();
            assert_eq!(running(&ics, &date.to_string()).len(), 1);
            let next = (date + Days::new(1)).to_string();
            assert!(running(&ics, &next).is_empty(), "{day}");
        }
        // Days are wall-clock days: this one ends 2026-03-29 12:00 CEST, after only 23 hours.
        let ics = event("DTSTART;TZID=Europe/Berlin:20260328T120000\nDURATION:P1D");
        let ev = &parse_ics(&ics)[0];
        let to = "2026-04-10T00:00:00Z".parse().unwrap();
        let shown = |from: &str| !occurrences(ev, from.parse().unwrap(), to, &mut 10).is_empty();
        assert!(shown("2026-03-29T09:59:59Z"));
        assert!(!shown("2026-03-29T10:00:00Z"));
    }

    #[test]
    fn running_recurring_events() {
        let master = "UID:a\nDTSTART:20260223T090000Z\nRRULE:FREQ=WEEKLY;COUNT=4\nDURATION:P8D";
        // 03-02 ends on 03-10, 03-09 runs, 03-16 is upcoming.
        assert_eq!(
            between(&event(master), "2026-03-10", "2026-03-24"),
            ["2026-03-02T09:00", "2026-03-09T09:00", "2026-03-16T09:00"]
        );
        let excluded = event(&format!("{master}\nEXDATE:20260302T090000Z"));
        let moved = event(
            "UID:a\nRECURRENCE-ID:20260309T090000Z\nDTSTART:20260301T090000Z\n\
             DTEND:20260312T090000Z",
        );
        assert_eq!(
            between(&format!("{excluded}{moved}"), "2026-03-10", "2026-03-24"),
            ["2026-03-01T09:00", "2026-03-16T09:00"]
        );
        let all_day = event(
            "DTSTART;VALUE=DATE:20260301\nDTEND;VALUE=DATE:20260304\nRRULE:FREQ=WEEKLY;COUNT=3",
        );
        assert_eq!(running(&all_day, "2026-03-10"), ["03-08", "03-15"]);
        assert_eq!(running(&all_day, "2026-03-11"), ["03-15"]);
        // An instance that started long ago is still found.
        let long = event("DTSTART:20250101T090000Z\nRRULE:FREQ=YEARLY;COUNT=2\nDURATION:P500D");
        assert_eq!(
            between(&long, "2026-03-10", "2026-03-24"),
            ["2025-01-01T09:00", "2026-01-01T09:00"]
        );
    }

    #[test]
    fn giant_durations_are_bounded() {
        for end in [
            "DURATION:P4294967295W",
            "DURATION:P18446744073709551615D",
            "DURATION:PT18446744073709551615H",
            "DURATION:P99999999DT99999999999999H99999999999999999M9S",
            "DTEND:99991231T235959Z",
        ] {
            for start in ["00010101T000000Z", "99991231T000000Z"] {
                for rrule in ["", "RRULE:FREQ=DAILY"] {
                    still_shown(&format!("DTSTART:{start}\n{rrule}\n{end}"));
                }
            }
        }
        let ics = event("DTSTART:00010101T000000Z\nRRULE:FREQ=DAILY\nDURATION:P999999999W");
        let from = "2026-01-01T00:00:00Z".parse().unwrap();
        let mut budget = 100;
        let found = occurrences(&parse_ics(&ics)[0], from, from, &mut budget);
        assert!(found.len() <= 100);
        assert_eq!(budget, 0);
        let mut budget = FEED_BUDGET;
        let found = occurrences(&parse_ics(&ics)[0], from, from, &mut budget);
        assert!(found.len() <= MAX_PER_EVENT as usize + 1);
    }
}
